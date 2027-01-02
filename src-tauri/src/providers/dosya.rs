//! Dosya Storage Provider: the native REST API of dosya.dev
//!
//! Auth: `Authorization: Bearer dos_...`, the API key created in Profile >
//! API keys, stored as the profile password. One profile reads and writes one
//! workspace: the `workspace_id` option, or the only workspace the key
//! reaches. The API is addressed by id (`fld_...`, `file_...`); the
//! workspace root has no folder id. Paths resolve through a path to folder id
//! cache primed from `GET /api/folders/tree` and filled by listings; files are
//! found by listing their folder.
//!
//! Reference: <https://dosya.dev/developer/api/> and the rclone `dosya`
//! backend Dosya wrote (rclone v1.76). The behaviour below follows both:
//!
//! - Upload: `POST /api/upload/init`, then one `PUT /api/upload/<session>`
//!   when the server answers no `resumable` layout (up to 50 MiB), else the
//!   parts of the layout the server chose (part 1 alone first: the server
//!   opens the storage upload on it), then `POST .../complete`. A failed
//!   upload releases its session (`DELETE /api/upload/<session>`), and an
//!   init refused with `concurrent_upload_limit` waits for a free slot.
//! - Download: `GET /api/files/<id>/download` answers 302 to a presigned
//!   storage URL, which is fetched WITHOUT the `Authorization` header (the
//!   storage refuses a request that carries both, and the key must not leave
//!   the API). The client follows no redirect at all.
//! - Delete: `trash_only=1` by default, and `permanent=1` for the purge of an
//!   item where it is. An item of the trash is purged by a `DELETE` with no
//!   flag, which Dosya applies in two stages: it purges what is in the trash
//!   and only trashes what is not, so an item restored meanwhile survives.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use bytes::Bytes;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Method, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use super::{
    response_bytes_with_limit, sanitize_api_error, FileVersion, HttpRetryConfig, ProviderConfig,
    ProviderError, ProviderTransferExecutorKind, ProviderType, RemoteEntry, ShareLinkCapabilities,
    ShareLinkInfo, ShareLinkOptions, ShareLinkResult, StorageInfo, StorageProvider,
    TransferOptimizationHints, AEROFTP_USER_AGENT, MAX_DOWNLOAD_TO_BYTES,
};

/// The documented API base. Fixed: tests point a provider at a local double
/// through `api_base` directly.
pub const DOSYA_API_BASE: &str = "https://api.dosya.dev/api";

/// The host of [`DOSYA_API_BASE`], for the surfaces that show a host.
pub const DOSYA_API_HOST: &str = "api.dosya.dev";

/// Files asked per listing page: the largest the API serves.
const LIST_PER_PAGE: u32 = 500;
/// A listing that still names pages past this is an error, not a shorter one.
const LIST_MAX_PAGES: u32 = 10_000;
/// The largest file the API takes in one PUT: above it the init answers a
/// part layout. Also the most an upload holds in memory for that PUT.
const SINGLE_PUT_MAX: u64 = 52_428_800;
/// The largest part a layout may ask for before it is refused: every part
/// is held in memory while it is sent (the documented size is 10 MiB).
const PART_MAX: u64 = 64 * 1024 * 1024;
/// Parts of one file in flight after part 1 (rclone's default).
const PART_CONCURRENCY: usize = 4;
/// Wait between two inits refused with `concurrent_upload_limit`.
const UPLOAD_SLOT_WAIT: Duration = Duration::from_secs(5);
/// How long an upload waits for a free slot: the server retires an idle
/// session after 10 minutes, so a slot frees up within that.
const UPLOAD_SLOT_MAX_WAIT: Duration = Duration::from_secs(600);
/// A release of an upload session is best effort and bounded.
const SESSION_RELEASE_TIMEOUT: Duration = Duration::from_secs(10);
/// A folder purge answers 202 with `complete:false` while it works in
/// bounded passes; it is sent again at most this many times.
const FOLDER_DELETE_MAX_PASSES: u32 = 1_000;
/// Search results asked per page (the API's maximum).
const SEARCH_PER_PAGE: u32 = 100;
/// Search pages read before a search walks the listings instead.
const SEARCH_MAX_PAGES: u32 = 50;
/// The shortest password a share link accepts.
const SHARE_PASSWORD_MIN_CHARS: usize = 8;
/// Longest file name, in characters, after the server trims it.
const FILE_NAME_MAX_CHARS: usize = 255;
/// Longest folder name segment, in characters.
const FOLDER_NAME_MAX_CHARS: usize = 100;
/// Parallel transfer workers (clones sharing the client and the caches).
const DOSYA_TRANSFER_MAX_SESSIONS: u16 = 4;
/// The header that tells the API which workspace an id written a moment ago
/// lives in (its id index lags about a second behind a write).
const WORKSPACE_HINT: &str = "x-dosya-workspace";
/// The source modification time an upload stores, Unix seconds.
const SOURCE_MTIME: &str = "x-dosya-source-mtime";
/// The SHA-256 a single PUT is checked against by the server.
const SHA256_HEADER: &str = "x-dosya-sha256";

#[cfg(debug_assertions)]
fn dosya_log(msg: &str) {
    eprintln!("[dosya] {}", msg);
}

#[cfg(not(debug_assertions))]
fn dosya_log(_msg: &str) {}

// ─── Config ───

/// What a Dosya profile holds: the API key and, optionally, the workspace.
#[derive(Clone)]
pub struct DosyaConfig {
    pub api_key: SecretString,
    /// `ws_...`; `None` adopts the only workspace the key reaches.
    pub workspace_id: Option<String>,
    pub initial_path: Option<String>,
}

impl std::fmt::Debug for DosyaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DosyaConfig")
            .field("api_key", &"<redacted>")
            .field("workspace_id", &self.workspace_id)
            .field("initial_path", &self.initial_path)
            .finish()
    }
}

/// The workspace the options name, if any: `workspace_id` from the CLI, rclone
/// and launch URLs; `bucket` from the connection form, which keeps it where
/// the S3 mode of the same account keeps its workspace.
pub(crate) fn workspace_option(extra: &HashMap<String, String>) -> Option<&str> {
    ["workspace_id", "workspace", "bucket"]
        .iter()
        .filter_map(|key| extra.get(*key))
        .map(|workspace| workspace.trim())
        .find(|workspace| !workspace.is_empty())
}

impl DosyaConfig {
    /// The API key from the profile password (the username is not used), and
    /// the workspace from the `workspace_id` option.
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let key = config
            .password
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                ProviderError::InvalidConfig(
                    "Dosya API key is required (Profile > API keys on dosya.dev, starts with dos_)"
                        .into(),
                )
            })?;
        if HeaderValue::from_str(&format!("Bearer {key}")).is_err() {
            return Err(ProviderError::InvalidConfig(
                "The Dosya API key holds characters an HTTP header cannot carry".into(),
            ));
        }
        let workspace_id = workspace_option(&config.extra).map(str::to_string);
        Ok(Self {
            api_key: SecretString::from(key.to_string()),
            workspace_id,
            initial_path: config.initial_path.clone(),
        })
    }
}

// ─── API shapes ───

/// A timestamp the API sends as Unix seconds, integer or fractional; also
/// read from a numeric string. Anything else is no time.
fn de_unix<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    })
}

/// A flag the API sends as `true`/`false` or `1`/`0`.
fn de_flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match value {
        Some(serde_json::Value::Bool(b)) => b,
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    })
}

/// A parent id the row may carry or not: `None` when the field is absent,
/// `Some(None)` for `null` (the workspace root), `Some(Some(id))` for a
/// folder. A trash row that does not say where it was must not pass for a
/// root-level item.
fn de_present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Ok(Some(Option::<String>::deserialize(d)?))
}

/// The parent a row says it has: `None` when it does not say, else the
/// parent with the root as `Some(None)`; an empty id is the root.
fn stated_parent(field: &Option<Option<String>>) -> Option<Option<&str>> {
    field
        .as_ref()
        .map(|p| p.as_deref().filter(|p| !p.is_empty()))
}

/// A size the API sends as a number or a numeric string.
fn de_u64<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    })
}

#[derive(Debug, Default, Deserialize)]
struct ApiError {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    max_concurrent_uploads: Option<u64>,
}

impl ApiError {
    /// The machine code, where the official SDK reads it: `code`, then
    /// `error_code`, then an `error` that is itself a code
    /// (`folder_locked`, `version_conflict`, `quota`). Empty when none is.
    fn machine_code(&self) -> &str {
        let machine_error = self.error.as_deref().filter(|e| {
            e.starts_with(|c: char| c.is_ascii_lowercase())
                && e.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        });
        self.code
            .as_deref()
            .or(self.error_code.as_deref())
            .or(machine_error)
            .unwrap_or("")
    }
}

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(default)]
    ok: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct Workspace {
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct WorkspacesResponse {
    #[serde(default)]
    workspaces: Vec<Workspace>,
    #[serde(default)]
    user_email: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Storage {
    #[serde(default, deserialize_with = "de_u64")]
    used: u64,
    #[serde(default, deserialize_with = "de_u64")]
    total: u64,
    #[serde(default)]
    free: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct WorkspaceResponse {
    #[serde(default)]
    storage: Storage,
}

#[derive(Debug, Clone, Deserialize)]
struct FolderRow {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "de_present")]
    parent_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "de_unix")]
    created_at: Option<f64>,
    #[serde(default, deserialize_with = "de_unix")]
    updated_at: Option<f64>,
    #[serde(default, deserialize_with = "de_unix")]
    deleted_at: Option<f64>,
    #[serde(default, deserialize_with = "de_flag")]
    is_trash_root: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct FileRow {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "de_u64")]
    size_bytes: u64,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default, deserialize_with = "de_unix")]
    created_at: Option<f64>,
    #[serde(default, deserialize_with = "de_unix")]
    updated_at: Option<f64>,
    #[serde(default, deserialize_with = "de_unix")]
    deleted_at: Option<f64>,
    #[serde(default, deserialize_with = "de_present")]
    folder_id: Option<Option<String>>,
    #[serde(default)]
    content_hash: Option<String>,
    #[serde(default)]
    current_version: Option<u64>,
    /// Dosya sends this on trashed folders only: see [`FileRow::is_trash_item`].
    #[serde(default)]
    is_trash_root: Option<serde_json::Value>,
}

impl FileRow {
    /// Whether a row of the top-level trash listing is an item of its own
    /// there. File rows do not carry `is_trash_root`, so a missing flag
    /// counts; only a stated `false` says the file went with its folder.
    fn is_trash_item(&self) -> bool {
        match &self.is_trash_root {
            Some(serde_json::Value::Bool(root)) => *root,
            Some(serde_json::Value::Number(root)) => root.as_i64() != Some(0),
            _ => true,
        }
    }
}

/// What `GET /files/<id>` or `GET /folders/<id>` says of an item's place:
/// a trashed item carries `deleted_at` (a folder also `is_deleted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrashState {
    Trashed,
    /// The answer says it is not deleted: restored since the trash list.
    Live,
    /// The answer does not say: no item object, or neither field.
    Unknown,
}

fn trash_state(item: Option<&serde_json::Value>) -> TrashState {
    let Some(item) = item.and_then(serde_json::Value::as_object) else {
        return TrashState::Unknown;
    };
    let deleted_at = item.get("deleted_at");
    let is_deleted = item.get("is_deleted");
    // Each field in its own format; `None` for a value that is neither, so
    // a word the parser does not know never reads as "deleted".
    let when = |v: &serde_json::Value| match v {
        serde_json::Value::Null => Some(false),
        serde_json::Value::Number(n) => n.as_f64().map(|n| n > 0.0),
        serde_json::Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                Some(false)
            } else if s.parse::<f64>().is_ok_and(|n| n > 0.0)
                || chrono::DateTime::parse_from_rfc3339(s).is_ok()
            {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    };
    let flag = |v: &serde_json::Value| match v {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "0" | "false" => Some(false),
            "1" | "true" => Some(true),
            _ => None,
        },
        serde_json::Value::Null => Some(false),
        _ => None,
    };
    let fields = [deleted_at.map(when), is_deleted.map(flag)];
    if fields.iter().any(|f| matches!(f, Some(None))) {
        return TrashState::Unknown;
    }
    if fields.contains(&Some(Some(true))) {
        TrashState::Trashed
    } else if fields.contains(&Some(Some(false))) {
        TrashState::Live
    } else {
        TrashState::Unknown
    }
}

#[derive(Debug, Deserialize)]
struct Pagination {
    #[serde(default)]
    total_pages: Option<u32>,
}

/// Both arrays are required: the API sends them even when they are empty,
/// and an answer without one must not read as an empty folder.
#[derive(Debug, Deserialize)]
struct ListResponse {
    folders: Vec<FolderRow>,
    files: Vec<FileRow>,
    #[serde(default)]
    pagination: Option<Pagination>,
    /// The folders from the root to the one listed, as they are now.
    #[serde(default)]
    breadcrumbs: Option<Vec<Breadcrumb>>,
}

#[derive(Debug, Deserialize)]
struct Breadcrumb {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct TreeResponse {
    folders: Vec<FolderRow>,
}

#[derive(Debug, Deserialize)]
struct FolderCreated {
    folder: FolderRef,
    #[serde(default)]
    created_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct FolderRef {
    id: String,
}

#[derive(Debug, Deserialize)]
struct NameReply {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CopyReply {
    file_id: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeleteReply {
    #[serde(default)]
    permanent: Option<bool>,
    #[serde(default)]
    complete: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Resumable {
    #[serde(default, deserialize_with = "de_u64")]
    part_size: u64,
    #[serde(default, deserialize_with = "de_u64")]
    total_parts: u64,
}

#[derive(Debug, Deserialize)]
struct InitResponse {
    session_id: String,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    resumable: Option<Resumable>,
}

#[derive(Debug, Deserialize)]
struct UploadedFile {
    #[serde(default, deserialize_with = "de_u64")]
    size_bytes: u64,
    #[serde(default)]
    content_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UploadDone {
    file: UploadedFile,
}

#[derive(Debug, Deserialize)]
struct SessionStatus {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    file_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VersionRow {
    #[serde(default, deserialize_with = "de_u64")]
    version_number: u64,
    #[serde(default, deserialize_with = "de_u64")]
    size_bytes: u64,
    #[serde(default, deserialize_with = "de_unix")]
    created_at: Option<f64>,
    #[serde(default)]
    uploader_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VersionsResponse {
    #[serde(default)]
    current_version: Option<u64>,
    #[serde(default)]
    versions: Vec<VersionRow>,
}

#[derive(Debug, Deserialize)]
struct RestoreReply {
    #[serde(default)]
    version: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ShareLink {
    #[serde(default, alias = "link_id")]
    id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, deserialize_with = "de_unix")]
    created_at: Option<f64>,
    #[serde(default, deserialize_with = "de_unix")]
    expires_at: Option<f64>,
    #[serde(default, deserialize_with = "de_flag")]
    is_password_protected: bool,
    #[serde(default, deserialize_with = "de_flag")]
    is_revoked: bool,
}

#[derive(Debug, Deserialize)]
struct ShareCreated {
    link: ShareLink,
}

#[derive(Debug, Deserialize)]
struct ShareList {
    #[serde(default)]
    links: Vec<ShareLink>,
}

#[derive(Debug, Deserialize)]
struct SearchPagination {
    #[serde(default, deserialize_with = "de_flag")]
    has_more: bool,
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    files: Vec<FileRow>,
    folders: Vec<FolderRow>,
    #[serde(default)]
    pagination: Option<SearchPagination>,
}

/// One item of the trash, as a window that lists it names it: its id, its
/// kind and, when known, its name.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DosyaTrashItem {
    pub id: String,
    pub is_folder: bool,
    #[serde(default)]
    pub name: Option<String>,
}

/// What an upload session says of itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionState {
    /// The file is stored.
    Complete,
    /// The server gave the upload up.
    Failed,
    /// Not complete yet.
    Open,
    /// The status could not be read, or says none of these.
    Unknown,
}

/// What a path names on the server.
#[derive(Debug, Clone)]
enum Item {
    Root,
    Folder(FolderRow),
    File(FileRow),
}

/// One folder's listing, every page read, each id once.
#[derive(Debug, Default)]
struct Listing {
    folders: Vec<FolderRow>,
    files: Vec<FileRow>,
    /// The names from the root to the folder listed, when Dosya says them.
    way: Option<Vec<String>>,
}

impl Listing {
    /// Whether the folder listed is the one at `path` now, by the way Dosya
    /// gives with the listing: the id asked may come from the cache, and the
    /// folder have moved since.
    fn is_at(&self, path: &str) -> bool {
        path == "/"
            || self.way.as_ref().is_some_and(|way| {
                way.iter()
                    .map(String::as_str)
                    .eq(path.trim_start_matches('/').split('/'))
            })
    }
}

// ─── Helpers ───

/// RFC 3339 of a Unix time in seconds, to the second.
fn rfc3339(secs: Option<f64>) -> Option<String> {
    let secs = secs?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    chrono::DateTime::from_timestamp(secs.trunc() as i64, 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// The SHA-256 a file row carries, lowercase hex, when it is one.
fn sha256_of(row: &FileRow) -> Option<String> {
    sha256_hex(row.content_hash.as_deref()?)
}

/// `text` as a SHA-256 in lowercase hex, when it is one.
fn sha256_hex(text: &str) -> Option<String> {
    let hash = text.trim().to_ascii_lowercase();
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then_some(hash)
}

/// Whether a name the server listed can be a path segment here.
fn listable_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

/// The most characters Dosya stores in the name of a folder or of a file.
fn name_max_chars(folder: bool) -> usize {
    if folder {
        FOLDER_NAME_MAX_CHARS
    } else {
        FILE_NAME_MAX_CHARS
    }
}

/// Why a name cannot be stored under exactly that name, or `None`. The server
/// strips path separators and control characters before it stores a name, so
/// a name holding one would land under another name than the path asks for.
fn name_refusal(name: &str, folder: bool) -> Option<String> {
    let max = name_max_chars(folder);
    if name.is_empty() || name == "." || name == ".." {
        return Some(format!("'{name}' is not a name Dosya can store"));
    }
    if name.chars().count() > max {
        return Some(format!(
            "Dosya {} names hold at most {max} characters",
            if folder { "folder" } else { "file" }
        ));
    }
    if name.contains(['/', '\\']) || name.chars().any(char::is_control) {
        return Some(format!(
            "'{}' holds a path separator or a control character, which Dosya removes from names",
            name.escape_debug()
        ));
    }
    if name.trim() != name {
        return Some(format!(
            "'{name}' starts or ends with a space, which Dosya trims from names"
        ));
    }
    None
}

/// How the refusal of [`DosyaProvider::refuse_restore_under_trashed`] opens
/// when it found the folder above in the trash. Nothing was sent then.
const HOLDER_IN_TRASH: &str = "The folder that held it is still in the Dosya trash";

/// The error of a restore for the trash window. `PARENT_IN_TRASH:` before it
/// is the one failure the window tries again, once it has restored another
/// folder (`HOLDER_IN_TRASH_MARKER` in DosyaTrashManager.tsx, which does not
/// show it): any other may have been applied, or stays refused.
pub(crate) fn restore_error_text(error: &ProviderError) -> String {
    match error {
        ProviderError::Other(why) if why.starts_with(HOLDER_IN_TRASH) => {
            format!("PARENT_IN_TRASH: {why}")
        }
        other => other.to_string(),
    }
}

/// Why a copy into the folder `parent` was given up.
fn folder_moved(parent: &str) -> String {
    format!("the folder '{parent}' was moved or replaced during the copy")
}

/// A copy that was made, in a folder that could not be read again after it.
fn copied_folder_unread(to_abs: &str, error: &ProviderError) -> ProviderError {
    ProviderError::PartialCopy(format!(
        "'{to_abs}' was copied, but its folder could not be read again ({error}): list it before trying again"
    ))
}

/// The name a copy holds until the file it replaces is in the trash, within
/// the length the server stores.
fn temp_copy_name(name: &str) -> String {
    let suffix = format!(
        ".aeroftp-copy-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let kept: String = name
        .chars()
        .take(FILE_NAME_MAX_CHARS - suffix.len())
        .collect();
    format!("{kept}{suffix}")
}

/// `text` with every Dosya API key (`dos_` and what follows it, up to the
/// first character no key holds) replaced by `dos_[redacted]`.
fn redact_api_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("dos_") {
        out.push_str(&rest[..at]);
        out.push_str("dos_[redacted]");
        let key = &rest[at + 4..];
        let end = key
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(key.len());
        rest = &key[end..];
    }
    out.push_str(rest);
    out
}

/// Why a trash command cannot name `id`, if it cannot: an empty id (which
/// would make `DELETE /files/` a route of its own) or one that is not of the
/// kind the command acts on (`file_` for a file, `fld_` for a folder).
fn trash_id_refusal(id: &str, is_folder: bool) -> Option<String> {
    let (prefix, kind) = if is_folder {
        ("fld_", "folder")
    } else {
        ("file_", "file")
    };
    (id.len() <= prefix.len() || !id.starts_with(prefix))
        .then(|| format!("'{id}' is not the id of a Dosya {kind}"))
}

/// How much later than asked a share link may expire and still count as the
/// expiry asked: `expires_at` is in seconds, so only its rounding, to the
/// minute at most.
const SHARE_EXPIRY_SLACK_SECS: i64 = 60;

/// Why the expiry a share link came back with is not the one asked at
/// `asked_at` for `until` (Unix seconds), if it is not. Earlier is fine (a
/// workspace cap only shortens), unless already past.
fn share_expiry_refusal(returned: Option<f64>, asked_at: i64, until: i64) -> Option<String> {
    let Some(returned) = returned.filter(|t| t.is_finite() && *t > 0.0) else {
        return Some("without the expiry asked".into());
    };
    let returned = returned.trunc() as i64;
    if returned > until.saturating_add(SHARE_EXPIRY_SLACK_SECS) {
        return Some(format!(
            "to expire at {returned}, later than the {until} asked (Unix seconds)"
        ));
    }
    if returned <= asked_at {
        return Some(format!("already expired at {returned} (Unix seconds)"));
    }
    None
}

/// Whether a presigned download URL may be fetched: https, and http on a
/// loopback host only for a provider pointed at the local test double.
fn grant_scheme_allowed(url: &reqwest::Url, loopback_http: bool) -> bool {
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => {
            loopback_http && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        }
        _ => false,
    }
}

/// Whether a 5xx comes from a gateway or the edge in front of Dosya (502 to
/// 504, and Cloudflare's 520 to 527), which does not know what the server
/// behind it did with the request.
fn gateway_answer(status: StatusCode) -> bool {
    matches!(status.as_u16(), 502..=504 | 520..=527)
}

/// The refusal to purge an item that is not in the trash any more.
fn restored_meanwhile(id: &str) -> ProviderError {
    ProviderError::Other(format!(
        "'{id}' is no longer in the Dosya trash (restored since the trash was listed), so it was not purged: refresh the trash"
    ))
}

fn folder_delete_unfinished(id: &str) -> ProviderError {
    ProviderError::ServerError(format!(
        "Dosya did not finish deleting folder {id} within {FOLDER_DELETE_MAX_PASSES} passes"
    ))
}

/// The refusal of a download whose bytes are not as many as Dosya lists.
fn not_the_listed_size(what: &str, received: u64, listed: u64) -> ProviderError {
    ProviderError::TransferFailed(format!(
        "{what}: Dosya lists {listed} bytes and its storage sent {received}, so nothing was saved"
    ))
}

fn unix_mtime(time: Option<std::time::SystemTime>) -> Option<u64> {
    time?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
        .filter(|s| *s > 0)
}

// ─── Provider ───

/// The native Dosya backend. See the module documentation.
pub struct DosyaProvider {
    config: DosyaConfig,
    client: reqwest::Client,
    api_base: String,
    connected: bool,
    current_path: String,
    workspace_id: String,
    workspace_name: String,
    account_email: Option<String>,
    /// Absolute folder path (never `/`) to its `fld_` id, shared with the
    /// transfer workers cloned from this session.
    paths: PathCache,
    retry: HttpRetryConfig,
    slot_wait: Duration,
    slot_max_wait: Duration,
    /// Accept a download grant over plain http on a loopback host. Always
    /// `false` in the app; the test double sets it.
    loopback_grants: bool,
    /// Whether the request that stores the upload of this session may be on
    /// its way: its own in every transfer worker.
    finish: FinishMark,
}

impl DosyaProvider {
    /// Leaves nothing of the session before: a refused connect must not
    /// answer with its account or its workspace.
    fn forget_session(&mut self) {
        self.connected = false;
        self.workspace_id.clear();
        self.workspace_name.clear();
        self.account_email = None;
        self.paths.clear();
        self.current_path = "/".into();
    }

    /// Build the provider and its HTTP client, with the limits of
    /// [`crate::providers::http_limits`]. Nothing is sent until `connect`.
    ///
    /// The client follows no redirect: the only one the API answers is the
    /// download grant, read by hand and fetched without the key.
    pub fn new(config: DosyaConfig) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(AEROFTP_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(crate::providers::http_limits::limit(Duration::from_secs(
                30,
            )))
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ))
            .build()
            .unwrap_or_default();
        Self {
            config,
            client,
            api_base: DOSYA_API_BASE.to_string(),
            connected: false,
            current_path: "/".into(),
            workspace_id: String::new(),
            workspace_name: String::new(),
            account_email: None,
            paths: PathCache::default(),
            retry: HttpRetryConfig::default(),
            slot_wait: UPLOAD_SLOT_WAIT,
            slot_max_wait: UPLOAD_SLOT_MAX_WAIT,
            loopback_grants: false,
            finish: FinishMark::default(),
        }
    }

    fn clone_worker(&self) -> Self {
        Self {
            config: self.config.clone(),
            client: self.client.clone(),
            api_base: self.api_base.clone(),
            connected: self.connected,
            current_path: self.current_path.clone(),
            workspace_id: self.workspace_id.clone(),
            workspace_name: self.workspace_name.clone(),
            account_email: self.account_email.clone(),
            // The same cache, not a copy: an id one session forgets (a
            // rename, a delete, a restore) is forgotten by every worker.
            paths: self.paths.clone(),
            retry: self.retry.clone(),
            slot_wait: self.slot_wait,
            slot_max_wait: self.slot_max_wait,
            loopback_grants: self.loopback_grants,
            finish: FinishMark::default(),
        }
    }

    /// The workspace this session reads and writes (empty before `connect`).
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    fn url(&self, path_and_query: &str) -> String {
        format!("{}{}", self.api_base, path_and_query)
    }

    fn bearer(&self) -> Result<HeaderValue, ProviderError> {
        let mut value =
            HeaderValue::from_str(&format!("Bearer {}", self.config.api_key.expose_secret()))
                .map_err(|_| ProviderError::AuthenticationFailed("Invalid Dosya API key".into()))?;
        value.set_sensitive(true);
        Ok(value)
    }

    fn ws(&self) -> String {
        urlencoding::encode(&self.workspace_id).into_owned()
    }

    /// Send one API request: the key on it, the workspace hint on a by-id
    /// route, a JSON body when given. A refusal (429) is retried after its
    /// `Retry-After`; a 5xx only when `safe` (a read, or a write that is
    /// harmless to repeat); a 409 or any other answer never.
    async fn send(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&serde_json::Value>,
        by_id: bool,
        safe: bool,
    ) -> Result<reqwest::Response, ProviderError> {
        let url = self.url(path_and_query);
        let bearer = self.bearer()?;
        let hint = HeaderValue::from_str(&self.workspace_id).ok();
        let body = body.map(|b| b.to_string());
        let config = if safe {
            self.retry.clone().for_safe_operation()
        } else {
            self.retry.clone()
        };
        let resp = super::send_with_retry_replayable(
            &self.client,
            || {
                let mut req = self
                    .client
                    .request(method.clone(), &url)
                    .header(AUTHORIZATION, bearer.clone());
                if by_id {
                    if let Some(hint) = &hint {
                        req = req.header(WORKSPACE_HINT, hint.clone());
                    }
                }
                if let Some(body) = &body {
                    req = req
                        .header(CONTENT_TYPE, "application/json")
                        .body(body.clone());
                }
                req
            },
            &config,
        )
        .await
        .map_http_err(|e| {
            ProviderError::NetworkError(format!("Dosya request failed: {}", e.without_url()))
        })?;
        dosya_log(&format!(
            "{} {} -> {}",
            method,
            path_and_query.split('?').next().unwrap_or(""),
            resp.status().as_u16()
        ));
        Ok(resp)
    }

    /// A successful answer as `T`, after checking the `ok` field of its
    /// envelope; any other answer through [`Self::classify`].
    async fn json<T: serde::de::DeserializeOwned>(
        resp: reqwest::Response,
        what: &str,
    ) -> Result<T, ProviderError> {
        Self::json_hiding(resp, what, &[]).await
    }

    /// [`Self::json`] for a request that sent the values `sent`, which no
    /// error shows even when the server repeats them.
    async fn json_hiding<T: serde::de::DeserializeOwned>(
        resp: reqwest::Response,
        what: &str,
        sent: &[String],
    ) -> Result<T, ProviderError> {
        let status = resp.status();
        let body = response_bytes_with_limit(resp, 16 * 1024 * 1024).await?;
        let refused = |status: u16| {
            let text = String::from_utf8_lossy(&body);
            if sent.is_empty() {
                return Self::classify(status, &text, what);
            }
            let shown = super::json_reply_without_sent_values(&text, sent)
                .unwrap_or_else(|| super::reply_with_a_sent_value(body.len()));
            Self::classify(status, &shown, what)
        };
        if !status.is_success() {
            return Err(refused(status.as_u16()));
        }
        if let Ok(Envelope { ok: Some(false) }) = serde_json::from_slice::<Envelope>(&body) {
            return Err(refused(400));
        }
        serde_json::from_slice(&body).map_err(|e| {
            ProviderError::ParseError(format!(
                "{what}: unexpected Dosya answer ({})",
                super::json_parse_error(&e)
            ))
        })
    }

    /// A successful answer whose body is not needed, after the same checks.
    async fn expect_ok(resp: reqwest::Response, what: &str) -> Result<(), ProviderError> {
        Self::json::<serde_json::Value>(resp, what)
            .await
            .map(|_| ())
    }

    async fn error_from(resp: reqwest::Response, what: &str) -> ProviderError {
        let status = resp.status().as_u16();
        let body = super::error_body_excerpt(resp, 16 * 1024).await;
        Self::classify(status, &body, what)
    }

    /// The error of a refused request, by HTTP status and `error_code`. The
    /// body is `{ok:false, error, error_code}` from the API, or plain text
    /// from the edge in front of it (`error code: 1015`).
    fn classify(status: u16, body: &str, what: &str) -> ProviderError {
        let parsed = serde_json::from_str::<ApiError>(body).unwrap_or_default();
        // An API key the server repeats in its message never reaches the
        // caller: redacted before the shared scrub (which may shorten the
        // text) and again after it (which decodes escapes).
        let scrub = |text: &str| redact_api_keys(&sanitize_api_error(&redact_api_keys(text)));
        let detail = parsed
            .error
            .as_deref()
            .map(scrub)
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| scrub(body));
        let code = parsed.machine_code();
        let lower = detail.to_ascii_lowercase();
        match (status, code) {
            (_, "concurrent_upload_limit") => ProviderError::ServerError(format!(
                "{what}: Dosya allows {} uploads in flight per user and they are all taken ({detail})",
                parsed
                    .max_concurrent_uploads
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "a fixed number of".into())
            )),
            (_, "hash_mismatch") | (_, "upload_declared_size_mismatch") => {
                ProviderError::TransferFailed(format!(
                    "{what}: Dosya received other bytes than were sent ({detail})"
                ))
            }
            (_, "version_conflict") => {
                ProviderError::AlreadyExists(format!("{what}: {detail}"))
            }
            (401, _) => ProviderError::AuthenticationFailed(format!(
                "Dosya refused the API key ({detail}): check that it is current and not revoked"
            )),
            (403, _) if lower.contains("anchored") => ProviderError::PermissionDenied(format!(
                "{what}: this Dosya API key is anchored at a folder, and such a key works only over WebDAV or the S3 gateway: use one of those, or a key reaching the whole workspace ({detail})"
            )),
            (403, _) if lower.contains("surface") => ProviderError::PermissionDenied(format!(
                "{what}: this Dosya API key does not allow the REST API: enable it for the key or use a protocol it allows ({detail})"
            )),
            (403, _) => ProviderError::PermissionDenied(format!("{what}: {detail}")),
            (404, _) => ProviderError::NotFound(what.to_string()),
            (409, _) => ProviderError::AlreadyExists(format!("{what}: {detail}")),
            (411, _) => ProviderError::TransferFailed(format!("{what}: {detail}")),
            (413, _) => ProviderError::FileTooLarge(format!("{what}: {detail}")),
            // On the code, not on English words: "storage" is also in a
            // region or a location refusal.
            (_, "quota") => ProviderError::QuotaExceeded(format!("{what}: {detail}")),
            // A workspace size cap is a 400 with words only and no code: the
            // kind follows the status, the server's words stay in the detail.
            (429, _) => ProviderError::ServerError(format!(
                "{what}: rate limited by Dosya, try again later ({detail})"
            )),
            (500..=599, _) => {
                ProviderError::ServerError(format!("{what}: Dosya answered HTTP {status} ({detail})"))
            }
            _ => ProviderError::Other(format!("{what}: Dosya answered HTTP {status}: {detail}")),
        }
    }

    // ─── Paths ───

    fn normalize_path(path: &str) -> String {
        // Spaces are part of a name: ` a` and `a ` are not `a`.
        let mut parts: Vec<&str> = Vec::new();
        for seg in path.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        if parts.is_empty() {
            "/".into()
        } else {
            format!("/{}", parts.join("/"))
        }
    }

    fn resolve_path(&self, path: &str) -> String {
        if path.is_empty() || path == "." {
            return self.current_path.clone();
        }
        if path.starts_with('/') {
            Self::normalize_path(path)
        } else {
            Self::normalize_path(&format!("{}/{}", self.current_path, path))
        }
    }

    /// Split "/a/b/file.txt" -> ("/a/b", "file.txt").
    fn split_path(path: &str) -> (String, String) {
        match path.rfind('/') {
            Some(0) => ("/".into(), path[1..].to_string()),
            Some(pos) => (path[..pos].to_string(), path[pos + 1..].to_string()),
            None => ("/".into(), path.to_string()),
        }
    }

    fn join_path(parent: &str, name: &str) -> String {
        if parent == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", parent.trim_end_matches('/'))
        }
    }

    /// The paths of every folder in `rows` (a flat tree), by id. A folder
    /// whose chain of parents does not reach the root (an id missing, a row
    /// that does not say its parent, a cycle) gets no path.
    fn tree_paths(rows: &[FolderRow]) -> HashMap<String, String> {
        let by_id: HashMap<&str, &FolderRow> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
        let mut paths = HashMap::new();
        for row in rows {
            let mut names = Vec::new();
            let mut seen = HashSet::new();
            let mut cursor = Some(row);
            let mut rooted = false;
            while let Some(folder) = cursor {
                if !seen.insert(folder.id.as_str()) || !listable_name(&folder.name) {
                    break;
                }
                names.push(folder.name.as_str());
                match stated_parent(&folder.parent_id) {
                    Some(None) => {
                        rooted = true;
                        break;
                    }
                    Some(Some(parent)) => cursor = by_id.get(parent).copied(),
                    None => break,
                }
            }
            if rooted {
                names.reverse();
                paths.insert(row.id.clone(), format!("/{}", names.join("/")));
            }
        }
        paths
    }

    /// Every live folder of the workspace, in one call.
    async fn folder_tree(&self) -> Result<Vec<FolderRow>, ProviderError> {
        let resp = self
            .send(
                Method::GET,
                &format!("/folders/tree?workspace_id={}", self.ws()),
                None,
                false,
                true,
            )
            .await?;
        Ok(Self::json::<TreeResponse>(resp, "Folder tree")
            .await?
            .folders)
    }

    /// Seed the path cache from the folder tree, once per session. A server
    /// without the route leaves the cache to the listings.
    async fn prime_tree(&mut self) -> Result<(), ProviderError> {
        if !self.paths.claim_priming() {
            return Ok(());
        }
        match self.folder_tree().await {
            Ok(rows) => {
                for (id, path) in Self::tree_paths(&rows) {
                    self.paths.insert(path, id);
                }
                Ok(())
            }
            Err(ProviderError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Forget the cached ids of `path` and of everything under it.
    fn forget_folder(&mut self, path: &str) {
        self.paths.forget_subtree(path);
    }

    /// One folder's listing (`None` = the workspace root), every page read.
    /// Files are paged; the folders come whole on every page, so both are
    /// kept once by id. `name` narrows the listing to names holding it.
    ///
    /// The end is `pagination.total_pages`, or an empty page. An answer
    /// without `pagination` is read on until a page shorter than
    /// [`LIST_PER_PAGE`]; a page that repeats files only, an empty page before
    /// the last one the server counts, or a listing past
    /// [`LIST_MAX_PAGES`], is an error: a partial listing is never success,
    /// since a sync would act on it.
    async fn list_folder(
        &self,
        folder_id: Option<&str>,
        name: Option<&str>,
        trash: bool,
    ) -> Result<Listing, ProviderError> {
        let mut listing = Listing::default();
        let mut seen_folders = HashSet::new();
        let mut seen_files = HashSet::new();
        let mut page = 1u32;
        loop {
            if page > LIST_MAX_PAGES {
                return Err(ProviderError::ServerError(
                    "Dosya listing did not end".into(),
                ));
            }
            let mut query = format!(
                "/files?workspace_id={}&per_page={LIST_PER_PAGE}&sort=name&dir=asc&page={page}",
                self.ws()
            );
            if let Some(id) = folder_id {
                if trash {
                    query.push_str(&format!("&folder={}", urlencoding::encode(id)));
                } else {
                    query.push_str(&format!("&folder_id={}", urlencoding::encode(id)));
                }
            }
            if trash {
                query.push_str("&deleted=1");
            }
            if let Some(name) = name {
                query.push_str(&format!("&q={}", urlencoding::encode(name)));
            }
            let resp = self.send(Method::GET, &query, None, false, true).await?;
            let what = folder_id.unwrap_or("the workspace root");
            let page_rows: ListResponse = Self::json(resp, what).await?;
            let files_on_page = page_rows.files.len();
            let total_pages = page_rows.pagination.and_then(|p| p.total_pages);
            if page == 1 {
                listing.way = page_rows
                    .breadcrumbs
                    .map(|way| way.into_iter().map(|step| step.name).collect());
            }
            for folder in page_rows.folders {
                if seen_folders.insert(folder.id.clone()) {
                    listing.folders.push(folder);
                }
            }
            let mut new_files = 0usize;
            for file in page_rows.files {
                if seen_files.insert(file.id.clone()) {
                    listing.files.push(file);
                    new_files += 1;
                }
            }
            if files_on_page == 0 {
                if let Some(total) = total_pages.filter(|total| page < *total) {
                    return Err(ProviderError::ServerError(format!(
                        "{what}: Dosya sent an empty page {page} of a listing of {total} pages, so the listing is not complete"
                    )));
                }
                break;
            }
            let last = match total_pages {
                Some(total) => page >= total.max(1),
                None => files_on_page < LIST_PER_PAGE as usize,
            };
            // A page that adds no file is one already read, so the files of
            // the page asked for are missing.
            if new_files == 0 && (total_pages.is_some() || !last) {
                return Err(ProviderError::ServerError(format!(
                    "{what}: Dosya sent for page {page} of a listing only files of the pages before it, so the listing is not complete"
                )));
            }
            if last {
                break;
            }
            page += 1;
        }
        Ok(listing)
    }

    /// The folder id of an absolute path (`None` for the root): the cache,
    /// then the folder tree, then a walk of the listings from the deepest
    /// folder known.
    async fn folder_id(&mut self, abs: &str) -> Result<Option<String>, ProviderError> {
        if abs == "/" {
            return Ok(None);
        }
        if let Some(id) = self.paths.get(abs) {
            return Ok(Some(id));
        }
        self.prime_tree().await?;
        if let Some(id) = self.paths.get(abs) {
            return Ok(Some(id));
        }
        let mut current: Option<String> = None;
        let mut walked = String::from("/");
        for segment in abs.trim_start_matches('/').split('/') {
            let path = Self::join_path(&walked, segment);
            if let Some(id) = self.paths.get(&path) {
                current = Some(id);
                walked = path;
                continue;
            }
            let folder = self
                .child_folder(current.as_deref(), segment, &path)
                .await?;
            self.paths.insert(path.clone(), folder.id.clone());
            current = Some(folder.id);
            walked = path;
        }
        Ok(current)
    }

    /// The folder id of `abs` by a walk of the listings from the root that
    /// never reads the cache. A change acts on the item where it is now:
    /// never where a cached id, or a late answer another worker writes into
    /// the shared cache meanwhile, says it was. What the walk finds is
    /// cached for the listings.
    async fn folder_id_fresh(&mut self, abs: &str) -> Result<Option<String>, ProviderError> {
        if abs == "/" {
            return Ok(None);
        }
        let mut current: Option<String> = None;
        let mut walked = String::from("/");
        for segment in abs.trim_start_matches('/').split('/') {
            let path = Self::join_path(&walked, segment);
            let folder = match self.child_folder(current.as_deref(), segment, &path).await {
                Err(e @ ProviderError::NotFound(_)) => {
                    self.forget_folder(&path);
                    return Err(e);
                }
                found => found?,
            };
            self.paths.insert(path.clone(), folder.id.clone());
            current = Some(folder.id);
            walked = path;
        }
        Ok(current)
    }

    /// The folder and the file called exactly `name` in a folder. A row that
    /// says it is in another folder is neither: a server whose name search
    /// went past the folder asked would hand over the item of another path.
    async fn named(
        &self,
        folder_id: Option<&str>,
        name: &str,
    ) -> Result<(Option<FolderRow>, Option<FileRow>), ProviderError> {
        let listing = self.list_folder(folder_id, Some(name), false).await?;
        Ok(Self::named_in(listing, folder_id, name))
    }

    /// [`Self::named`] in a listing already read.
    fn named_in(
        listing: Listing,
        folder_id: Option<&str>,
        name: &str,
    ) -> (Option<FolderRow>, Option<FileRow>) {
        let here = |parent: &Option<Option<String>>| {
            stated_parent(parent).is_none_or(|stated| stated == folder_id)
        };
        (
            listing
                .folders
                .into_iter()
                .find(|f| f.name == name && here(&f.parent_id)),
            listing
                .files
                .into_iter()
                .find(|f| f.name == name && here(&f.folder_id)),
        )
    }

    /// The item called exactly `name` in a folder, if there is one. A file
    /// and a folder of that name side by side are refused: a delete, a rename
    /// or a share must not pick one of them.
    async fn child(
        &self,
        folder_id: Option<&str>,
        name: &str,
    ) -> Result<Option<Item>, ProviderError> {
        Self::only_one(self.named(folder_id, name).await?, name)
    }

    fn only_one(
        found: (Option<FolderRow>, Option<FileRow>),
        name: &str,
    ) -> Result<Option<Item>, ProviderError> {
        match found {
            (Some(_), Some(_)) => Err(ProviderError::Other(format!(
                "'{name}' names both a file and a folder here, so neither was used: rename one of them on dosya.dev"
            ))),
            (Some(folder), None) => Ok(Some(Item::Folder(folder))),
            (None, file) => Ok(file.map(Item::File)),
        }
    }

    /// The folder called `name` on the way to another item (`path` is its
    /// own). Only a folder can hold one, so a file of the same name beside
    /// it does not matter here.
    async fn child_folder(
        &self,
        folder_id: Option<&str>,
        name: &str,
        path: &str,
    ) -> Result<FolderRow, ProviderError> {
        match self.named(folder_id, name).await? {
            (Some(folder), _) => Ok(folder),
            (None, Some(_)) => Err(ProviderError::InvalidPath(format!(
                "'{path}' is not a folder"
            ))),
            (None, None) => Err(ProviderError::NotFound(path.to_string())),
        }
    }

    /// Whether the item `id` is in a folder under `name`.
    async fn is_named(
        &self,
        id: &str,
        folder_id: Option<&str>,
        name: &str,
    ) -> Result<bool, ProviderError> {
        let (folder, file) = self.named(folder_id, name).await?;
        Ok(folder.is_some_and(|f| f.id == id) || file.is_some_and(|f| f.id == id))
    }

    /// Whether `folder` or a folder above it is in the cache, so that a miss
    /// under it may come from an id that is no longer the one of that path.
    fn cached_on_the_way(&self, folder: &str) -> bool {
        let mut at = folder.to_string();
        while at != "/" {
            if self.paths.get(&at).is_some() {
                return true;
            }
            at = Self::split_path(&at).0;
        }
        false
    }

    /// [`Self::folder_id`], walked once more without the cache when a miss
    /// went through a cached folder.
    async fn folder_id_checked(&mut self, abs: &str) -> Result<Option<String>, ProviderError> {
        let cached = self.cached_on_the_way(abs);
        match self.folder_id(abs).await {
            Err(ProviderError::NotFound(_) | ProviderError::InvalidPath(_)) if cached => {
                self.folder_id_fresh(abs).await
            }
            other => other,
        }
    }

    /// What an absolute path names, its folders read from the cache. A miss
    /// under a cached folder, which another client may have deleted and made
    /// again, is looked up once more by a walk that does not read the cache;
    /// so is an item of a folder that is no longer at its path
    /// ([`Listing::is_at`]).
    async fn lookup(&mut self, abs: &str) -> Result<Item, ProviderError> {
        let cached = self.cached_on_the_way(&Self::split_path(abs).0);
        match self.lookup_in(abs, false).await {
            Err(ProviderError::NotFound(_) | ProviderError::InvalidPath(_)) if cached => {
                self.lookup_fresh(abs).await
            }
            other => other,
        }
    }

    /// What an absolute path names now, by a walk that never reads the
    /// cache ([`Self::folder_id_fresh`]): for every call that changes or
    /// removes the item it finds.
    async fn lookup_fresh(&mut self, abs: &str) -> Result<Item, ProviderError> {
        self.lookup_in(abs, true).await
    }

    async fn lookup_in(&mut self, abs: &str, fresh: bool) -> Result<Item, ProviderError> {
        if abs == "/" {
            return Ok(Item::Root);
        }
        let (parent, name) = Self::split_path(abs);
        let mut parent_id = if fresh {
            self.folder_id_fresh(&parent).await?
        } else {
            self.folder_id(&parent).await?
        };
        let mut listing = self
            .list_folder(parent_id.as_deref(), Some(&name), false)
            .await?;
        if !fresh && !listing.is_at(&parent) {
            self.forget_folder(&parent);
            parent_id = self.folder_id_fresh(&parent).await?;
            listing = self
                .list_folder(parent_id.as_deref(), Some(&name), false)
                .await?;
        }
        let found = Self::named_in(listing, parent_id.as_deref(), &name);
        match Self::only_one(found, &name)? {
            Some(Item::Folder(folder)) => {
                self.paths.insert(abs.to_string(), folder.id.clone());
                Ok(Item::Folder(folder))
            }
            Some(item) => Ok(item),
            None => {
                // A folder cached under this path is gone or moved.
                self.forget_folder(abs);
                Err(ProviderError::NotFound(abs.to_string()))
            }
        }
    }

    async fn lookup_file(&mut self, abs: &str) -> Result<FileRow, ProviderError> {
        Self::file_of(self.lookup(abs).await?, abs)
    }

    /// [`Self::lookup_file`] by a walk that never reads the cache.
    async fn lookup_file_fresh(&mut self, abs: &str) -> Result<FileRow, ProviderError> {
        Self::file_of(self.lookup_fresh(abs).await?, abs)
    }

    fn file_of(item: Item, abs: &str) -> Result<FileRow, ProviderError> {
        match item {
            Item::File(file) => Ok(file),
            _ => Err(ProviderError::InvalidPath(format!("'{abs}' is a folder"))),
        }
    }

    fn folder_entry(row: &FolderRow, path: String) -> RemoteEntry {
        let mut entry = RemoteEntry::directory(row.name.clone(), path);
        entry.modified = rfc3339(row.updated_at.or(row.created_at));
        entry.metadata.insert("id".into(), row.id.clone());
        if let Some(deleted) = rfc3339(row.deleted_at) {
            entry.metadata.insert("deleted_at".into(), deleted);
        }
        entry
    }

    fn file_entry(row: &FileRow, path: String) -> RemoteEntry {
        let mut metadata = HashMap::new();
        metadata.insert("id".to_string(), row.id.clone());
        if let Some(hash) = sha256_of(row) {
            metadata.insert("sha256".to_string(), hash);
        }
        if let Some(version) = row.current_version {
            metadata.insert("version".to_string(), version.to_string());
        }
        if let Some(deleted) = rfc3339(row.deleted_at) {
            metadata.insert("deleted_at".to_string(), deleted);
        }
        RemoteEntry {
            name: row.name.clone(),
            path,
            is_dir: false,
            size: row.size_bytes,
            modified: rfc3339(row.updated_at.or(row.created_at)),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: row.mime_type.clone(),
            metadata,
        }
    }

    // ─── Deletes ───

    /// `DELETE /files/<id>` with the flag that says what it does.
    async fn delete_file_id(&self, id: &str, permanent: bool) -> Result<(), ProviderError> {
        let flag = if permanent {
            "permanent=1"
        } else {
            "trash_only=1"
        };
        let path = format!("/files/{}?{flag}", urlencoding::encode(id));
        // A trash is safe to repeat; a purge is not sent twice on a 5xx.
        let resp = self
            .send(Method::DELETE, &path, None, true, !permanent)
            .await?;
        let reply: DeleteReply = Self::json(resp, id).await?;
        if permanent && reply.permanent == Some(false) {
            // A server that ignored the flag only trashed the file: the same
            // flagged request on a trashed file purges it.
            let resp = self.send(Method::DELETE, &path, None, true, false).await?;
            let again: DeleteReply = Self::json(resp, id).await?;
            if again.permanent == Some(false) {
                return Err(ProviderError::ServerError(format!(
                    "Dosya trashed {id} but did not purge it"
                )));
            }
        }
        Ok(())
    }

    /// `DELETE /folders/<id>` with its flag, sent again while the server
    /// answers 202 with `complete:false` (a large tree goes in passes).
    async fn delete_folder_id(&self, id: &str, permanent: bool) -> Result<(), ProviderError> {
        let flag = if permanent {
            "permanent=1"
        } else {
            "trash_only=1"
        };
        let path = format!("/folders/{}?{flag}", urlencoding::encode(id));
        let mut only_trashed = false;
        for _ in 0..FOLDER_DELETE_MAX_PASSES {
            let resp = self
                .send(Method::DELETE, &path, None, true, !permanent)
                .await?;
            let accepted = resp.status() == StatusCode::ACCEPTED;
            let reply: DeleteReply = Self::json(resp, id).await?;
            if !reply.complete.unwrap_or(!accepted) {
                continue;
            }
            if permanent && reply.permanent == Some(false) {
                // As for a file: a server that ignored the flag only trashed
                // the folder, and the same request purges a trashed one.
                if only_trashed {
                    return Err(ProviderError::ServerError(format!(
                        "Dosya trashed folder {id} but did not purge it"
                    )));
                }
                only_trashed = true;
                continue;
            }
            return Ok(());
        }
        Err(folder_delete_unfinished(id))
    }

    // ─── Trash ───

    /// The trash roots of the workspace: what was deleted, each with its id
    /// and kind in the metadata (`id`, `kind` = `file` or `folder`).
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let listing = self.list_folder(None, None, true).await?;
        let mut out = Vec::new();
        for folder in listing.folders.iter().filter(|f| f.is_trash_root) {
            let mut entry = Self::folder_entry(folder, format!("/{}", folder.name));
            entry.metadata.insert("kind".into(), "folder".into());
            out.push(entry);
        }
        for file in listing.files.iter().filter(|f| f.is_trash_item()) {
            let mut entry = Self::file_entry(file, format!("/{}", file.name));
            entry.metadata.insert("kind".into(), "file".into());
            out.push(entry);
        }
        Ok(out)
    }

    /// Put a trashed item back. The server refuses (409) a file whose folder
    /// is still in the trash, and one whose name is taken where it was.
    pub async fn restore_from_trash(
        &mut self,
        id: &str,
        is_folder: bool,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if let Some(refusal) = trash_id_refusal(id, is_folder) {
            return Err(ProviderError::InvalidPath(refusal));
        }
        if is_folder {
            self.refuse_restore_under_trashed(id).await?;
        }
        // Not a refusal: the item may be in either place.
        let unconfirmed = |why: String| {
            super::applied_unconfirmed(format!(
                "the restore of '{id}' was sent, but {why}: it may be back in its place or still in the Dosya trash, so look in both"
            ))
        };
        let route = if is_folder { "folders" } else { "files" };
        // A write: sent again on a refusal (429), never on a 5xx, which may
        // follow a restore that went through (docs/HTTP-RETRY-SAFETY.md).
        let resp = self
            .send(
                Method::PUT,
                &format!("/{route}/{}", urlencoding::encode(id)),
                None,
                true,
                false,
            )
            .await
            .map_err(|e| match e {
                // The key could not be put in a header: nothing was sent.
                ProviderError::AuthenticationFailed(_) => e,
                e => unconfirmed(format!("no answer came ({e})")),
            })?;
        let status = resp.status();
        if status.is_server_error() {
            return Err(unconfirmed(format!(
                "Dosya answered HTTP {}",
                status.as_u16()
            )));
        }
        if status == StatusCode::CONFLICT && !is_folder {
            // Two reasons share this status: the file's folder is still in the
            // trash, or its place holds a file of that name. Only Dosya's own
            // words tell them apart, so they are the message.
            return Err(
                match Self::error_from(resp, "Dosya did not restore the file").await {
                    ProviderError::AlreadyExists(said) => ProviderError::Other(said),
                    other => other,
                },
            );
        }
        Self::expect_ok(resp, id).await.map_err(|e| match e {
            // A success whose body was cut short or is not Dosya's.
            ProviderError::Timeout
            | ProviderError::TransferFailed(_)
            | ProviderError::ParseError(_)
                if status.is_success() =>
            {
                unconfirmed(format!("its answer could not be read ({e})"))
            }
            e => e,
        })?;
        // A restored folder may be renamed on a collision, or land at the root
        // when its parent is gone: the cache may no longer be true.
        self.paths.clear();
        Ok(())
    }

    /// Purge one trashed item for good: the item `id` names, and nothing
    /// else.
    pub async fn permanently_delete_trash(
        &mut self,
        id: &str,
        is_folder: bool,
    ) -> Result<(), ProviderError> {
        self.purge_trashed(id, is_folder, None).await
    }

    /// What `GET /folders/<id>` says of a folder, live or in the trash.
    async fn folder_detail(&self, id: &str) -> Result<serde_json::Value, ProviderError> {
        let path = format!("/folders/{}", urlencoding::encode(id));
        let resp = self.send(Method::GET, &path, None, true, true).await?;
        let reply: serde_json::Value = Self::json(resp, id).await?;
        Ok(reply.get("folder").cloned().unwrap_or_default())
    }

    /// Refuse to restore a folder while the one it was in is in the trash:
    /// Dosya refuses that for a file, but puts a folder in the root and
    /// answers 200. A parent that is gone (404) holds nothing back.
    async fn refuse_restore_under_trashed(&self, id: &str) -> Result<(), ProviderError> {
        let unknown = || {
            ProviderError::Other(format!(
                "Dosya does not say whether the folder that held '{id}' is in the trash, so nothing was restored"
            ))
        };
        let folder = self.folder_detail(id).await?;
        let parent = match folder.get("parent_id") {
            Some(serde_json::Value::Null) => return Ok(()),
            Some(serde_json::Value::String(p)) if p.is_empty() => return Ok(()),
            Some(serde_json::Value::String(p)) => p,
            _ => return Err(unknown()),
        };
        let parent = match self.folder_detail(parent).await {
            Err(ProviderError::NotFound(_)) => return Ok(()),
            answer => answer?,
        };
        match trash_state(Some(&parent)) {
            TrashState::Live => Ok(()),
            TrashState::Unknown => Err(unknown()),
            TrashState::Trashed => {
                let name = parent.get("name").and_then(|n| n.as_str()).unwrap_or("");
                Err(ProviderError::Other(format!(
                    "{HOLDER_IN_TRASH} ('{name}'), on its own or inside another folder: restore that folder first"
                )))
            }
        }
    }

    /// Whether the trash lists the file `id`. `name` narrows the search to a
    /// page; a miss is settled by the whole list.
    async fn trash_lists_file(&self, id: &str, name: Option<&str>) -> Result<bool, ProviderError> {
        let has = |listing: &Listing| {
            listing
                .files
                .iter()
                .any(|f| f.id == id && f.is_trash_item())
        };
        if name.is_some() && has(&self.list_folder(None, name, true).await?) {
            return Ok(true);
        }
        Ok(has(&self.list_folder(None, None, true).await?))
    }

    /// [`Self::permanently_delete_trash`] for an item whose `name` the caller
    /// may know.
    async fn purge_trashed(
        &mut self,
        id: &str,
        is_folder: bool,
        name: Option<&str>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if let Some(refusal) = trash_id_refusal(id, is_folder) {
            return Err(ProviderError::InvalidPath(refusal));
        }
        // A list read before another client restored the item must not purge
        // it from where it is now. A restore that lands before this read is
        // refused here, with nothing sent; one after it, by the purge itself.
        let route = if is_folder { "folders" } else { "files" };
        let resp = self
            .send(
                Method::GET,
                &format!("/{route}/{}", urlencoding::encode(id)),
                None,
                true,
                true,
            )
            .await?;
        // A trashed folder answers with its state, a trashed file with 404:
        // the trash itself then says whether the file is there.
        let state = if resp.status() == StatusCode::NOT_FOUND && !is_folder {
            let missing = Self::error_from(resp, id).await;
            if !self.trash_lists_file(id, name).await? {
                return Err(missing);
            }
            TrashState::Trashed
        } else {
            let reply: serde_json::Value = Self::json(resp, id).await?;
            trash_state(reply.get(if is_folder { "folder" } else { "file" }))
        };
        match state {
            TrashState::Trashed => {}
            TrashState::Live => return Err(restored_meanwhile(id)),
            TrashState::Unknown => {
                return Err(ProviderError::Other(format!(
                    "Dosya's answer for '{id}' does not say whether it is still in the trash, so it was not purged: nothing was deleted"
                )))
            }
        }
        self.purge_if_trashed(id, is_folder).await
    }

    /// Purge an item of the trash with a `DELETE` that carries no flag, sent
    /// again while a large folder goes in passes. On an item restored
    /// meanwhile it only sends it back to the trash and says so
    /// (`permanent:false`): the item is then put back, and the request is
    /// never repeated, since a second one would purge it. When the answer is
    /// lost nothing tells which of the two happened, and the error says so.
    async fn purge_if_trashed(&mut self, id: &str, is_folder: bool) -> Result<(), ProviderError> {
        let route = if is_folder { "folders" } else { "files" };
        let path = format!("/{route}/{}", urlencoding::encode(id));
        let unconfirmed = |why: String| {
            super::applied_unconfirmed(format!(
                "the purge of '{id}' was sent, but {why}: it may be deleted for good, still in the Dosya trash, or back in its place if it was restored meanwhile, so look in both"
            ))
        };
        for _ in 0..FOLDER_DELETE_MAX_PASSES {
            let resp = self
                .send(Method::DELETE, &path, None, true, false)
                .await
                .map_err(|e| match e {
                    // The key could not be put in a header: nothing was sent.
                    ProviderError::AuthenticationFailed(_) => e,
                    e => unconfirmed(format!("no answer came ({e})")),
                })?;
            let status = resp.status();
            if status.is_server_error() {
                return Err(unconfirmed(format!(
                    "Dosya answered HTTP {}",
                    status.as_u16()
                )));
            }
            let accepted = status == StatusCode::ACCEPTED;
            let reply: DeleteReply = Self::json(resp, id).await.map_err(|e| match e {
                // A success whose body was cut short or is not Dosya's.
                ProviderError::Timeout
                | ProviderError::TransferFailed(_)
                | ProviderError::ParseError(_)
                    if status.is_success() =>
                {
                    unconfirmed(format!("its answer could not be read ({e})"))
                }
                e => e,
            })?;
            if reply.permanent == Some(false) {
                return Err(match self.restore_from_trash(id, is_folder).await {
                    Ok(()) => restored_meanwhile(id),
                    Err(e) if super::was_applied(&e) => ProviderError::Other(format!(
                        "'{id}' was restored while it was being purged: it was not purged, but Dosya sent it to the trash again, and putting it back was not confirmed ({e})"
                    )),
                    Err(e) => ProviderError::Other(format!(
                        "'{id}' was restored while it was being purged: it was not purged, but it is in the Dosya trash again and could not be put back ({e})"
                    )),
                });
            }
            if reply.complete.unwrap_or(!accepted) {
                return Ok(());
            }
        }
        Err(folder_delete_unfinished(id))
    }

    /// Purge every trash root there is now.
    pub async fn empty_trash(&mut self) -> Result<u64, ProviderError> {
        let items: Vec<DosyaTrashItem> = self
            .list_trash()
            .await?
            .into_iter()
            .map(|mut entry| DosyaTrashItem {
                id: entry.metadata.remove("id").unwrap_or_default(),
                is_folder: entry.metadata.get("kind").map(String::as_str) == Some("folder"),
                name: Some(entry.name),
            })
            .collect();
        self.purge_trash_items(&items).await
    }

    /// Purge the trash items given and no other, one by one: the API has no
    /// bulk purge. The purge of a folder takes with it what was trashed from
    /// inside it, which the list showed as roots of their own: such an item
    /// answers "not found", and the trash is listed again at the end to be
    /// sure it is gone.
    pub async fn purge_trash_items(
        &mut self,
        items: &[DosyaTrashItem],
    ) -> Result<u64, ProviderError> {
        let mut missing: Option<ProviderError> = None;
        let mut missing_ids = HashSet::new();
        for item in items {
            match self
                .purge_trashed(&item.id, item.is_folder, item.name.as_deref())
                .await
            {
                Ok(()) => {}
                Err(e @ ProviderError::NotFound(_)) => {
                    missing_ids.insert(item.id.as_str());
                    missing.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(e) = missing {
            let left = self.list_trash().await?;
            if left.iter().any(|i| {
                i.metadata
                    .get("id")
                    .is_some_and(|id| missing_ids.contains(id.as_str()))
            }) {
                return Err(e);
            }
        }
        Ok(items.len() as u64)
    }

    /// Purge what `path` names: the live item there, else its trash root.
    /// With `identity` (the id captured before a delete that sent the item
    /// to the trash) only the trashed item with that id is purged: found
    /// live, it was restored since, and it is kept. Without one, a trash root
    /// is purged only when it is the one row with the path's name that states
    /// the path's parent as its own: a parent that is not found, a row that
    /// does not say where it was, or two candidates, purge nothing. A trash
    /// root is read again before its purge, so a restore after the trash was
    /// listed and before that read keeps it.
    async fn purge_path(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        if abs == "/" {
            return Err(ProviderError::PermissionDenied(
                "The Dosya workspace root cannot be deleted".into(),
            ));
        }
        // A folder id cached before another client moved a folder would
        // name another item: a purge walks the way again. Only a purge with
        // no identity acts on a live item.
        let live = if identity.is_none() {
            self.lookup_fresh(&abs).await
        } else {
            Err(ProviderError::NotFound(abs.clone()))
        };
        match live {
            Ok(Item::File(file)) => {
                self.delete_file_id(&file.id, true).await?;
                return Ok(true);
            }
            Ok(Item::Folder(folder)) => {
                self.delete_folder_id(&folder.id, true).await?;
                self.forget_folder(&abs);
                return Ok(true);
            }
            Ok(Item::Root) | Err(ProviderError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let (parent, name) = Self::split_path(&abs);
        let trash = self.list_folder(None, Some(&name), true).await?;
        let (files, folders): (Vec<&FileRow>, Vec<&FolderRow>) = match identity {
            Some(id) => (
                trash
                    .files
                    .iter()
                    .filter(|f| f.id == id && f.name == name && f.is_trash_item())
                    .collect(),
                trash
                    .folders
                    .iter()
                    .filter(|f| f.id == id && f.name == name && f.is_trash_root)
                    .collect(),
            ),
            None => {
                let parent_id = match self.folder_id_fresh(&parent).await {
                    Ok(id) => id,
                    // Nothing says where to look: the root is not a guess.
                    Err(ProviderError::NotFound(_)) => return Ok(false),
                    Err(e) => return Err(e),
                };
                let here = Some(parent_id.as_deref());
                (
                    trash
                        .files
                        .iter()
                        .filter(|f| {
                            f.name == name
                                && f.is_trash_item()
                                && stated_parent(&f.folder_id) == here
                        })
                        .collect(),
                    trash
                        .folders
                        .iter()
                        .filter(|f| {
                            f.name == name && f.is_trash_root && stated_parent(&f.parent_id) == here
                        })
                        .collect(),
                )
            }
        };
        // The trash list may be older than a restore: the purge reads the
        // item again and refuses one that is live, as the trash commands do.
        let (id, is_folder) = match (files.as_slice(), folders.as_slice()) {
            ([file], []) => (file.id.clone(), false),
            ([], [folder]) => (folder.id.clone(), true),
            _ => return Ok(false),
        };
        self.purge_trashed(&id, is_folder, Some(&name)).await?;
        Ok(true)
    }

    /// The file a copy to `to_abs` would replace, in the folder `parent_id`;
    /// a folder of that name is refused.
    async fn copy_target(
        &self,
        parent_id: Option<&str>,
        to_abs: &str,
    ) -> Result<Option<FileRow>, ProviderError> {
        let (_, to_name) = Self::split_path(to_abs);
        match self.child(parent_id, &to_name).await? {
            Some(Item::Folder(_)) => Err(ProviderError::AlreadyExists(format!(
                "'{to_abs}' is a folder"
            ))),
            Some(Item::File(file)) => Ok(Some(file)),
            _ => Ok(None),
        }
    }

    /// Whether a move of item `id` into `parent_id` took the name `to_name`:
    /// the reply's `name` when it gives one, else the destination listing.
    /// `Ok(false)` when the item is there under its old name `from_name` (a
    /// server that ignored `name`); an error when it is not there at all.
    async fn move_took_name(
        &self,
        reply_name: Option<&str>,
        id: &str,
        parent_id: Option<&str>,
        from_name: &str,
        to_name: &str,
        what: &str,
    ) -> Result<bool, ProviderError> {
        if from_name == to_name {
            return Ok(true);
        }
        if let Some(name) = reply_name {
            return Ok(name == to_name);
        }
        if self.is_named(id, parent_id, to_name).await? {
            return Ok(true);
        }
        if self.is_named(id, parent_id, from_name).await? {
            return Ok(false);
        }
        Err(ProviderError::ServerError(format!(
            "{what}: Dosya accepted the move, but the item is not in the destination"
        )))
    }

    /// The end of a move that kept the old name and whose rename then failed
    /// with `why`: the item goes back where it was, so the call that fails
    /// changed nothing. When it cannot, the error says where the item is.
    async fn undo_move(
        &mut self,
        id: &str,
        is_folder: bool,
        from_abs: &str,
        to_parent_id: Option<&str>,
        to_abs: &str,
        why: ProviderError,
    ) -> Result<(), ProviderError> {
        let (from_parent, from_name) = Self::split_path(from_abs);
        let (to_parent, to_name) = Self::split_path(to_abs);
        // Only the answer of the rename may have been lost.
        if matches!(self.is_named(id, to_parent_id, &to_name).await, Ok(true)) {
            return Ok(());
        }
        let back = async {
            let parent = self.folder_id_fresh(&from_parent).await?;
            let (route, holder) = if is_folder {
                ("folders", "parent_id")
            } else {
                ("files", "folder_id")
            };
            let mut body = serde_json::json!({ "name": from_name });
            body[holder] = serde_json::json!(parent);
            let path = format!("/{route}/{}/move", urlencoding::encode(id));
            let resp = self
                .send(Method::PUT, &path, Some(&body), true, false)
                .await?;
            Self::expect_ok(resp, from_abs).await
        }
        .await;
        Err(match back {
            Ok(()) => why,
            Err(e) => ProviderError::Other(format!(
                "'{from_abs}' was moved but could not take the name '{to_name}' ({why}), nor go back ({e}): it is now at '{}'",
                Self::join_path(&to_parent, &from_name)
            )),
        })
    }

    // ─── Downloads ───

    /// The presigned URL of a file (a version of it when given): the 302 of
    /// `/download`, read by hand, never followed with the key.
    async fn download_grant(
        &self,
        file_id: &str,
        version: Option<&str>,
        what: &str,
    ) -> Result<reqwest::Url, ProviderError> {
        let mut path = format!("/files/{}/download", urlencoding::encode(file_id));
        if let Some(version) = version {
            path.push_str(&format!("?version={}", urlencoding::encode(version)));
        }
        let resp = self.send(Method::GET, &path, None, true, true).await?;
        if !resp.status().is_redirection() {
            if resp.status().is_success() {
                return Err(ProviderError::ServerError(format!(
                    "{what}: Dosya answered the download without a redirect"
                )));
            }
            return Err(Self::error_from(resp, what).await);
        }
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                ProviderError::ServerError(format!(
                    "{what}: Dosya redirected the download without a target"
                ))
            })?;
        let url = reqwest::Url::parse(location)
            .or_else(|_| reqwest::Url::parse(&self.api_base).and_then(|b| b.join(location)))
            .map_err(|_| {
                ProviderError::ServerError(format!(
                    "{what}: Dosya redirected the download to an address that does not parse"
                ))
            })?;
        if !grant_scheme_allowed(&url, self.loopback_grants) {
            return Err(ProviderError::ServerError(format!(
                "{what}: Dosya redirected the download to a non-https address, which was not fetched"
            )));
        }
        Ok(url)
    }

    /// Fetch a presigned URL: a plain request, no `Authorization`, no
    /// workspace hint. The grant is the only credential it needs.
    async fn fetch_grant(
        &self,
        url: &reqwest::Url,
        range: Option<&str>,
    ) -> Result<reqwest::Response, ProviderError> {
        let mut req = self.client.get(url.clone());
        if let Some(range) = range {
            req = req.header(reqwest::header::RANGE, range);
        }
        req.send().await.map_http_err(|e| {
            ProviderError::NetworkError(format!(
                "Dosya storage download failed: {}",
                e.without_url()
            ))
        })
    }

    /// The storage's answer for the whole of `file`, listed at `abs`, and the
    /// size it must have: the one Dosya lists, not the one the answer gives,
    /// since an answer cut short can still agree with itself. When the two
    /// differ the file is looked up once more: replaced meanwhile, it is the
    /// new one that comes; otherwise the download is refused.
    async fn open_whole(
        &mut self,
        abs: &str,
        mut file: FileRow,
    ) -> Result<(u64, reqwest::Response), ProviderError> {
        let mut looked_again = false;
        loop {
            let url = self.download_grant(&file.id, None, abs).await?;
            let resp = self.fetch_grant(&url, None).await?;
            if resp.status() != StatusCode::OK {
                return Err(ProviderError::TransferFailed(format!(
                    "{abs}: Dosya storage answered HTTP {}",
                    resp.status().as_u16()
                )));
            }
            match resp.content_length() {
                Some(sent) if sent != file.size_bytes => {
                    let refusal = not_the_listed_size(abs, sent, file.size_bytes);
                    if looked_again {
                        return Err(refusal);
                    }
                    file = self.changed_since(abs, &file, refusal).await?;
                    looked_again = true;
                }
                _ => return Ok((file.size_bytes, resp)),
            }
        }
    }

    /// The file at `abs` now, when it is not the one `seen` any more; else
    /// `refusal`.
    async fn changed_since(
        &mut self,
        abs: &str,
        seen: &FileRow,
        refusal: ProviderError,
    ) -> Result<FileRow, ProviderError> {
        let now = self.lookup_file_fresh(abs).await?;
        if now.id == seen.id && now.size_bytes == seen.size_bytes {
            return Err(refusal);
        }
        Ok(now)
    }

    /// Stream a storage answer to `local_path`, which it replaces only when
    /// `total` bytes have come: the size Dosya lists.
    async fn save_body(
        resp: reqwest::Response,
        local_path: &str,
        total: u64,
        what: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use futures_util::StreamExt;
        let mut stream = Box::pin(crate::transfer_dag::throttle::throttle_stream(
            resp.bytes_stream(),
            crate::transfer_dag::governor::TransferDirection::Download,
        ));
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Create file failed: {e}")))?;
        let mut written: u64 = 0;
        if let Some(cb) = &on_progress {
            cb(0, total);
        }
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| {
                ProviderError::TransferFailed(format!("{what}: {}", e.without_url()))
            })?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(format!("Write error: {e}")))?;
            written += chunk.len() as u64;
            if let Some(cb) = &on_progress {
                cb(written, total);
            }
        }
        if written != total {
            return Err(not_the_listed_size(what, written, total));
        }
        atomic
            .commit()
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Failed to finalize download: {e}")))
    }

    // ─── Uploads ───

    /// Open an upload session, waiting for a free slot while the server
    /// answers `concurrent_upload_limit` (bounded by `slot_max_wait`). The
    /// wait is long enough for the folder `parent` to be moved: it is looked
    /// up again before each new try.
    async fn init_upload(
        &mut self,
        parent: &str,
        mut body: serde_json::Value,
        what: &str,
    ) -> Result<InitResponse, ProviderError> {
        let started = tokio::time::Instant::now();
        loop {
            // Not replayed on a 5xx: an init that reached the server opened a
            // session, and a second one would hold a second slot.
            let resp = self
                .send(Method::POST, "/upload/init", Some(&body), false, false)
                .await?;
            let status = resp.status();
            if status.is_success() {
                return Self::json(resp, what).await;
            }
            let text = super::error_body_excerpt(resp, 16 * 1024).await;
            let busy = serde_json::from_str::<ApiError>(&text)
                .is_ok_and(|e| e.machine_code() == "concurrent_upload_limit");
            if busy && started.elapsed() + self.slot_wait <= self.slot_max_wait {
                dosya_log("every upload slot is taken, waiting for one");
                tokio::time::sleep(self.slot_wait).await;
                body["folder_id"] = serde_json::json!(self.folder_id_fresh(parent).await?);
                continue;
            }
            return Err(Self::classify(status.as_u16(), &text, what));
        }
    }

    /// The release of an upload session, armed: see [`SessionRelease`].
    fn session_release(&self, session: &str) -> SessionRelease {
        SessionRelease {
            client: self.client.clone(),
            url: self.url(&format!("/upload/{}", urlencoding::encode(session))),
            bearer: self.bearer().ok(),
            finish: self.finish.clone(),
        }
    }

    /// Send the request that stores an upload, its single PUT or `complete`.
    /// The mark is up from the moment each one leaves, after the wait of the
    /// request limiter, and down again when the server refused it (429) or
    /// was never reached: those two alone are sent again.
    async fn send_finish(
        &self,
        mut build: impl FnMut() -> reqwest::RequestBuilder + Send,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut attempt = 0u32;
        loop {
            let sent = super::http_retry::send_rebuilt_async_with_budget(
                || {
                    self.finish.raise();
                    std::future::ready(Ok::<_, reqwest::Error>(build()))
                },
                &self.retry,
                |e| e,
                false,
                &mut 0,
            )
            .await;
            let asked_wait = match &sent {
                Ok(resp) if resp.status() == StatusCode::TOO_MANY_REQUESTS => {
                    super::http_retry::parse_retry_after(resp)
                }
                Err(e) if e.is_connect() => None,
                _ => return sent,
            };
            self.finish.lower();
            let timed_out = sent.as_ref().is_err_and(|e| e.is_timeout());
            if timed_out || attempt >= self.retry.max_retries {
                return sent;
            }
            let wait = asked_wait
                .unwrap_or_else(|| super::http_retry::calculate_delay(attempt, &self.retry));
            if super::copy_stop::stopped_during(wait).await {
                return super::copy_stop::keep_refusal(sent);
            }
            attempt += 1;
        }
    }

    /// What the status route says of a session.
    async fn session_state(&self, session: &str) -> SessionState {
        let path = format!("/upload/{}/status", urlencoding::encode(session));
        let Ok(resp) = self.send(Method::GET, &path, None, false, true).await else {
            return SessionState::Unknown;
        };
        let Ok(reply) = Self::json::<SessionStatus>(resp, "upload status").await else {
            return SessionState::Unknown;
        };
        match reply.status.as_deref() {
            Some("complete") if reply.file_id.is_some() => SessionState::Complete,
            Some("failed") => SessionState::Failed,
            Some("pending" | "uploading") => SessionState::Open,
            _ => SessionState::Unknown,
        }
    }

    /// The outcome of an upload whose last request came back with `error`
    /// instead of the stored file, read from the session status. `refused`
    /// says that Dosya itself answered it: a session still open is then one
    /// that did not complete. After a lost answer or a gateway's, an open
    /// session may be completing still, and a status that cannot be read says
    /// nothing: the error is [`super::applied_unconfirmed`], on which nothing
    /// sends the file again and the session is not deleted.
    async fn settle_upload(
        &self,
        session: &str,
        refused: bool,
        error: ProviderError,
        what: &str,
    ) -> Result<(), ProviderError> {
        match self.session_state(session).await {
            SessionState::Complete => Ok(()),
            SessionState::Failed => Err(error),
            SessionState::Open if refused => Err(error),
            SessionState::Open | SessionState::Unknown => {
                Err(super::applied_unconfirmed(format!(
                    "{what} was sent, but Dosya did not say whether it stored it ({error}): list its folder again before uploading it again"
                )))
            }
        }
    }

    /// [`Self::settle_upload`] for a last request that got no answer: one
    /// that never reached the server stored nothing.
    async fn settle_unanswered(
        &self,
        session: &str,
        e: reqwest::Error,
        what: &str,
    ) -> Result<(), ProviderError> {
        let never_sent = e.is_connect();
        let error = super::http_send_error(e, |e| {
            ProviderError::TransferFailed(format!("{what}: {}", e.without_url()))
        });
        if never_sent {
            return Err(error);
        }
        self.settle_upload(session, false, error, what).await
    }

    /// The stored file a 2xx answer to an upload describes, or `None` when
    /// the answer could not be read and the session says it is complete.
    async fn upload_done(
        &self,
        session: &str,
        resp: reqwest::Response,
        what: &str,
    ) -> Result<Option<UploadedFile>, ProviderError> {
        let accepted = resp.status().is_success();
        match Self::json::<UploadDone>(resp, what).await {
            Ok(done) => Ok(Some(done.file)),
            Err(
                e @ (ProviderError::Timeout
                | ProviderError::TransferFailed(_)
                | ProviderError::ParseError(_)),
            ) if accepted => self
                .settle_upload(session, false, e, what)
                .await
                .map(|()| None),
            Err(e) => Err(e),
        }
    }

    /// The single PUT of a file of at most [`SINGLE_PUT_MAX`] bytes, with
    /// its SHA-256 for the server to check. Only a refusal (429) or a refused
    /// connection is sent again; after a 5xx the session status says whether
    /// it landed, since a second PUT would store a second version.
    async fn put_whole(
        &self,
        session: &str,
        data: Bytes,
        mtime: Option<u64>,
        progress: &super::upload_progress::UploadProgress,
        what: &str,
    ) -> Result<(), ProviderError> {
        use sha2::{Digest, Sha256};
        let sent_hash = hex::encode(Sha256::digest(&data));
        let url = self.url(&format!("/upload/{}", urlencoding::encode(session)));
        let bearer = self.bearer()?;
        let len = data.len() as u64;
        let sent = self
            .send_finish(|| {
                let mut req = self
                    .client
                    .put(&url)
                    .header(AUTHORIZATION, bearer.clone())
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .header(CONTENT_LENGTH, len)
                    .header(SHA256_HEADER, sent_hash.as_str());
                if let Some(mtime) = mtime {
                    req = req.header(SOURCE_MTIME, mtime.to_string());
                }
                req.body(progress.bytes_body(data.clone()))
            })
            .await;
        let resp = match sent {
            Ok(resp) if resp.status().is_server_error() => {
                let refused = !gateway_answer(resp.status());
                let error = Self::error_from(resp, what).await;
                return self.settle_upload(session, refused, error, what).await;
            }
            Ok(resp) => resp,
            Err(e) => return self.settle_unanswered(session, e, what).await,
        };
        let Some(file) = self.upload_done(session, resp, what).await? else {
            return Ok(());
        };
        if file.size_bytes != len {
            return Err(ProviderError::TransferFailed(format!(
                "{what}: Dosya stored {} bytes of {len}",
                file.size_bytes
            )));
        }
        if let Some(stored) = file.content_hash.filter(|h| !h.is_empty()) {
            // Shown only when it is a hash: any other text of an answer may
            // hold what the request sent.
            let Some(stored) = sha256_hex(&stored) else {
                return Err(ProviderError::TransferFailed(format!(
                    "{what}: Dosya gave for the stored file a checksum that is not a SHA-256, so the upload could not be checked"
                )));
            };
            if stored != sent_hash {
                return Err(ProviderError::TransferFailed(format!(
                    "{what}: checksum mismatch, sent sha256 {sent_hash}, Dosya stored {stored}"
                )));
            }
        }
        Ok(())
    }

    /// The parts of the layout the server chose: part 1 alone, then the rest
    /// a few at a time, each read from the file and sent again on a refusal
    /// or a 5xx (a part is idempotent per number), then `complete`. Every
    /// part is read from `file`, opened when `source` was observed: a path
    /// opened again could give the bytes of another file put there between
    /// two parts. The source is checked before `complete`, which makes the
    /// parts the current version of the file: one rewritten meanwhile would
    /// be half old bytes and half new.
    #[allow(clippy::too_many_arguments)]
    async fn put_parts(
        &self,
        session: &str,
        source: &super::upload_source::UploadSource,
        file: &tokio::sync::Mutex<tokio::fs::File>,
        part_size: u64,
        total_parts: u64,
        progress: &super::upload_progress::UploadProgress,
        what: &str,
    ) -> Result<(), ProviderError> {
        use futures_util::StreamExt;
        let size = source.size();
        let mtime = unix_mtime(source.modified());
        let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let part = |n: u64| {
            let sent = Arc::clone(&sent);
            async move {
                let offset = (n - 1) * part_size;
                let len = part_size.min(size - offset);
                let data = read_part(file, offset, len).await?;
                let path = format!("/upload/{}/part/{n}", urlencoding::encode(session));
                let resp = self
                    .send_bytes(Method::PUT, &path, data, &format!("{what} (part {n})"))
                    .await?;
                if !resp.status().is_success() {
                    return Err(Self::error_from(resp, &format!("{what} (part {n})")).await);
                }
                Self::expect_ok(resp, what).await?;
                let done = sent.fetch_add(len, std::sync::atomic::Ordering::Relaxed) + len;
                progress.report(done);
                Ok::<(), ProviderError>(())
            }
        };
        // The server opens the storage upload on part 1: any part sent
        // before it would open an upload of its own.
        part(1).await?;
        let mut rest = futures_util::stream::iter(2..=total_parts)
            .map(part)
            .buffer_unordered(PART_CONCURRENCY);
        while let Some(result) = rest.next().await {
            result?;
        }
        drop(rest);
        source
            .ensure_handle_unchanged(&*file.lock().await, what)
            .await?;
        source.ensure_unchanged(what).await?;

        let path = format!("/upload/{}/complete", urlencoding::encode(session));
        let url = self.url(&path);
        let bearer = self.bearer()?;
        // A 5xx, a 409 or a lost answer is read from the session status:
        // `complete` is not sent again on them.
        let sent = self
            .send_finish(|| {
                let mut req = self.client.post(&url).header(AUTHORIZATION, bearer.clone());
                if let Some(mtime) = mtime {
                    req = req.header(SOURCE_MTIME, mtime.to_string());
                }
                req
            })
            .await;
        let resp = match sent {
            Ok(resp)
                if resp.status().is_server_error() || resp.status() == StatusCode::CONFLICT =>
            {
                let refused = !gateway_answer(resp.status());
                let error = Self::error_from(resp, what).await;
                return self.settle_upload(session, refused, error, what).await;
            }
            Ok(resp) => resp,
            Err(e) => return self.settle_unanswered(session, e, what).await,
        };
        let Some(file) = self.upload_done(session, resp, what).await? else {
            return Ok(());
        };
        if file.size_bytes != size {
            return Err(ProviderError::TransferFailed(format!(
                "{what}: Dosya stored {} bytes of {size}",
                file.size_bytes
            )));
        }
        Ok(())
    }

    /// A raw body to the API, sent again on a refusal, a 5xx or a refused
    /// connection: for the idempotent writes only (an upload part).
    async fn send_bytes(
        &self,
        method: Method,
        path: &str,
        data: Bytes,
        what: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        let url = self.url(path);
        let bearer = self.bearer()?;
        let len = data.len() as u64;
        super::send_with_retry_replayable(
            &self.client,
            || {
                self.client
                    .request(method.clone(), &url)
                    .header(AUTHORIZATION, bearer.clone())
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .header(CONTENT_LENGTH, len)
                    .body(data.clone())
            },
            &self.retry.clone().for_safe_operation(),
        )
        .await
        .map_http_err(|e| ProviderError::TransferFailed(format!("{what}: {}", e.without_url())))
    }

    /// Copy a file by id into a folder under a name, renaming the copy when
    /// a server that ignores `name` gave it another one. An answer that does
    /// not give the name is checked in the folder. A copy that cannot take
    /// the name is sent to the trash, not left behind under another one. A
    /// copy whose answer is lost, unreadable or a server error may be there:
    /// the error is a partial copy, which nothing sends again.
    async fn copy_file_id(
        &self,
        id: &str,
        folder: Option<&str>,
        name: &str,
        what: &str,
    ) -> Result<String, ProviderError> {
        let body = serde_json::json!({ "folder_id": folder, "name": name });
        // The lookups before this one waited: a Stop pressed meanwhile is
        // seen before anything is written.
        super::copy_stop::stop_if_requested()?;
        // Not a refusal: the copy may have been made.
        let unconfirmed = |why: String| {
            ProviderError::PartialCopy(format!(
                "the copy to '{what}' was sent, but {why}: nothing was replaced, and the new file may be in that folder as '{name}', so look there before trying again"
            ))
        };
        let resp = self
            .send(
                Method::POST,
                &format!("/files/{}/copy", urlencoding::encode(id)),
                Some(&body),
                true,
                false,
            )
            .await
            .map_err(|e| match e {
                // The key could not be put in a header: nothing was sent.
                ProviderError::AuthenticationFailed(_) => e,
                e => unconfirmed(format!("no answer came ({e})")),
            })?;
        let status = resp.status();
        if status.is_server_error() {
            return Err(unconfirmed(format!(
                "Dosya answered HTTP {}",
                status.as_u16()
            )));
        }
        let reply: CopyReply = Self::json(resp, what).await.map_err(|e| match e {
            // A success whose body was cut short or is not Dosya's.
            ProviderError::Timeout
            | ProviderError::TransferFailed(_)
            | ProviderError::ParseError(_)
                if status.is_success() =>
            {
                unconfirmed(format!("its answer could not be read ({e})"))
            }
            e => e,
        })?;
        // The copy exists: a Stop pressed from here on leaves neither a copy
        // under another name nor one that was to be removed.
        super::copy_stop::finish_anyway(async {
            let took = match reply.name.as_deref() {
                Some(given) => Ok(given == name),
                None => self.is_named(&reply.file_id, folder, name).await,
            };
            let named = match took {
                Ok(true) => Ok(()),
                Ok(false) => self.rename_file_id(&reply.file_id, name, what).await,
                Err(e) => Err(e),
            };
            if let Err(e) = named {
                return Err(match self.delete_file_id(&reply.file_id, false).await {
                    Ok(()) => e,
                    Err(_) => ProviderError::PartialCopy(format!(
                        "the copy to '{what}' did not take its name ({e}): nothing was replaced, and the new file (id {}) may be left in that folder",
                        reply.file_id
                    )),
                });
            }
            Ok(reply.file_id)
        })
        .await
    }

    /// After an overwriting copy failed between the trash of the old file and
    /// the rename of the copy `copy` (at `temp` until then): `Ok` when the
    /// copy has the name after all (the answer was lost), else the old file
    /// goes back to its place and the copy to the trash. What could not be
    /// put right is named in the error. `trashed` says that the trash of the
    /// old file was confirmed: a listing that still shows it is then late.
    #[allow(clippy::too_many_arguments)]
    async fn undo_overwrite(
        &mut self,
        parent_id: Option<&str>,
        to_abs: &str,
        temp: &str,
        copy: &str,
        old: &str,
        trashed: bool,
        error: ProviderError,
    ) -> Result<(), ProviderError> {
        let (parent, name) = Self::split_path(to_abs);
        let (holder, seen) = match self.child(parent_id, &name).await {
            Ok(Some(Item::File(file))) => (Some(file.id), true),
            Ok(_) => (None, true),
            Err(_) => (None, false),
        };
        if holder.as_deref() == Some(copy) {
            return Ok(());
        }
        let restored = if !trashed && holder.as_deref() == Some(old) {
            Ok(())
        } else {
            self.restore_from_trash(old, false).await
        };
        let temp_path = Self::join_path(&parent, temp);
        let state = match restored {
            Ok(()) => match self.delete_file_id(copy, false).await {
                Ok(()) => "the old file is in its place".to_string(),
                Err(_) => format!(
                    "the old file is in its place, and the new copy is left at '{temp_path}'"
                ),
            },
            Err(why) if !seen => format!(
                "its folder could not be read, so check it on dosya.dev: the old file (id {old}) is there or in the Dosya trash ({why}), and the new copy is at '{to_abs}' or at '{temp_path}'"
            ),
            Err(why) if super::was_applied(&why) => format!(
                "the old file (id {old}) is in its place or in the Dosya trash ({why}), and the new copy is at '{temp_path}'"
            ),
            Err(why) => format!(
                "the old file is in the Dosya trash (id {old}) and could not be restored ({why}), and the new copy is at '{temp_path}'"
            ),
        };
        Err(ProviderError::PartialCopy(format!(
            "'{to_abs}' was not replaced ({error}): {state}"
        )))
    }

    /// The end of an overwriting copy whose old file was not found under the
    /// name any more: the copy takes the name when nothing else has it, and
    /// nothing is trashed but the copy itself when it cannot.
    async fn place_copy(
        &self,
        there: Result<bool, ProviderError>,
        parent_id: Option<&str>,
        copy: &str,
        temp: &str,
        to_abs: &str,
    ) -> Result<(), ProviderError> {
        let (_, name) = Self::split_path(to_abs);
        let why = match there {
            Ok(_) => match self.rename_file_id(copy, &name, to_abs).await {
                Ok(()) => return Ok(()),
                // The answer may be lost, and the name taken.
                Err(e) => match self.is_named(copy, parent_id, &name).await {
                    Ok(true) => return Ok(()),
                    _ => e,
                },
            },
            Err(e) => e,
        };
        let state = match self.delete_file_id(copy, false).await {
            Ok(()) => "nothing was replaced".to_string(),
            Err(_) => format!(
                "nothing was replaced, and the new copy is left in the folder it was written to, as '{temp}'"
            ),
        };
        Err(ProviderError::PartialCopy(format!(
            "'{to_abs}' changed while it was being replaced ({why}): {state}"
        )))
    }

    /// Whether the folder at `parent` is still the one with this id: another
    /// client can move it, and make a new one, while a copy is written in it.
    async fn is_folder_still(
        &mut self,
        parent: &str,
        id: Option<&str>,
    ) -> Result<bool, ProviderError> {
        match self.folder_id_fresh(parent).await {
            Ok(now) => Ok(now.as_deref() == id),
            Err(ProviderError::NotFound(_) | ProviderError::InvalidPath(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The end of a copy onto a free name: one written in a folder that was
    /// moved meanwhile is at another path, so it is taken back.
    async fn settle_free_copy(
        &mut self,
        parent: &str,
        parent_id: Option<&str>,
        copy: &str,
        to_abs: &str,
    ) -> Result<(), ProviderError> {
        match self.is_folder_still(parent, parent_id).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                let state = match self.delete_file_id(copy, false).await {
                    Ok(()) => "the copy was put in the trash".to_string(),
                    Err(_) => format!("the copy (id {copy}) is left in the folder that moved"),
                };
                Err(ProviderError::PartialCopy(format!(
                    "'{to_abs}' was not written: {}, and {state}",
                    folder_moved(parent)
                )))
            }
            Err(e) => Err(copied_folder_unread(to_abs, &e)),
        }
    }

    /// The end of a copy that took a name already used: the swap works by id,
    /// so in a folder moved meanwhile it was done at another path. It is not
    /// undone, since the file replaced was the one of that folder.
    async fn settle_replacing_copy(
        &mut self,
        parent: &str,
        parent_id: Option<&str>,
        to_abs: &str,
    ) -> Result<(), ProviderError> {
        match self.is_folder_still(parent, parent_id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ProviderError::PartialCopy(format!(
                "{}: the new file is in the folder that moved, not at '{to_abs}', and the one it replaced is in the Dosya trash",
                folder_moved(parent)
            ))),
            Err(e) => Err(copied_folder_unread(to_abs, &e)),
        }
    }

    async fn rename_file_id(&self, id: &str, name: &str, what: &str) -> Result<(), ProviderError> {
        let body = serde_json::json!({ "name": name });
        let resp = self
            .send(
                Method::PUT,
                &format!("/files/{}/rename", urlencoding::encode(id)),
                Some(&body),
                true,
                false,
            )
            .await?;
        Self::expect_ok(resp, what).await
    }

    /// The live links of an item, newest first as the server lists them.
    async fn item_links(&mut self, abs: &str) -> Result<Vec<ShareLink>, ProviderError> {
        let (route, id) = match self.lookup_fresh(abs).await? {
            Item::File(f) => ("files", f.id),
            Item::Folder(f) => ("folders", f.id),
            Item::Root => {
                return Err(ProviderError::InvalidPath(
                    "The workspace root has no share links".into(),
                ))
            }
        };
        let resp = self
            .send(
                Method::GET,
                &format!("/{route}/{}/share", urlencoding::encode(&id)),
                None,
                true,
                true,
            )
            .await?;
        let list: ShareList = Self::json(resp, abs).await?;
        Ok(list.links.into_iter().filter(|l| !l.is_revoked).collect())
    }

    async fn revoke_link(&self, link_id: &str, what: &str) -> Result<(), ProviderError> {
        if !super::is_link_id(link_id) {
            return Err(ProviderError::InvalidConfig(format!(
                "'{link_id}' is not a Dosya share link id"
            )));
        }
        let resp = self
            .send(
                Method::POST,
                &format!("/shares/{link_id}/revoke"),
                None,
                false,
                true,
            )
            .await?;
        if resp.status() == StatusCode::CONFLICT {
            // Already revoked: the link is gone, as asked.
            return Ok(());
        }
        Self::expect_ok(resp, what).await
    }

    /// What Dosya lists of the versions of a file.
    async fn versions_of(&self, id: &str, abs: &str) -> Result<VersionsResponse, ProviderError> {
        let resp = self
            .send(
                Method::GET,
                &format!("/files/{}/versions", urlencoding::encode(id)),
                None,
                true,
                true,
            )
            .await?;
        if !resp.status().is_success() {
            return Err(Self::error_from(resp, abs).await);
        }
        let text = super::version_listing_text(resp).await?;
        serde_json::from_str(&text).map_err(|e| {
            ProviderError::ParseError(format!(
                "{abs}: unexpected Dosya version listing ({})",
                super::json_parse_error(&e)
            ))
        })
    }

    /// The file id a version action of `path` acts on, read from the
    /// listing now (never from a cache), and the label of `version_id`.
    async fn version_target(
        &mut self,
        path: &str,
        version_id: &str,
    ) -> Result<(String, String, FileRow), ProviderError> {
        let abs = self.resolve_path(path);
        let file = self.lookup_file_fresh(&abs).await?;
        let label = super::version_label_of_file(version_id, &file.id, &abs)?.to_string();
        Ok((abs, label, file))
    }
}

/// The `DELETE /upload/<session>` of a session that will not complete, so
/// it does not hold one of the user's upload slots (the server retires an
/// unreleased one only after 15 minutes). Armed when made: dropped armed, as
/// when a cancel drops the upload future, it sends the release on a task of
/// its own, without the caller, unless the request that stores the upload may
/// be on its way ([`FinishMark`]): the session may then be a stored file.
/// Best effort and bounded by [`SESSION_RELEASE_TIMEOUT`].
struct SessionRelease {
    client: reqwest::Client,
    url: String,
    /// `None` once sent or disarmed.
    bearer: Option<HeaderValue>,
    finish: FinishMark,
}

impl SessionRelease {
    /// The session completed, or may still: nothing to release.
    fn disarm(mut self) {
        self.bearer = None;
    }

    /// Release now and wait for the answer, within the bound. The request
    /// runs on its own task, so a caller cancelled meanwhile does not stop it.
    async fn now(mut self) {
        if let Some(task) = self.send() {
            let _ = task.await;
        }
    }

    fn send(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let bearer = self.bearer.take()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let request = self
            .client
            .delete(std::mem::take(&mut self.url))
            .header(AUTHORIZATION, bearer);
        Some(runtime.spawn(async move {
            let _ = tokio::time::timeout(SESSION_RELEASE_TIMEOUT, request.send()).await;
        }))
    }
}

impl Drop for SessionRelease {
    fn drop(&mut self) {
        if !self.finish.is_up() {
            let _ = self.send();
        }
    }
}

/// Up while the request that stores an upload, sent, may have been applied
/// without its answer read: a cancel must not release the session then, nor
/// say that the file was not uploaded. Shared by an upload and its
/// [`SessionRelease`], never by two sessions.
#[derive(Clone, Default)]
struct FinishMark {
    up: Arc<std::sync::atomic::AtomicBool>,
    /// The flag of a caller that follows the same moment
    /// ([`StorageProvider::set_finish_dispatch_signal`]).
    caller: Arc<std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
}

impl FinishMark {
    fn raise(&self) {
        self.set(true);
    }

    fn lower(&self) {
        self.set(false);
    }

    fn set(&self, up: bool) {
        self.up.store(up, std::sync::atomic::Ordering::SeqCst);
        let caller = self.caller.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = caller.as_ref() {
            flag.store(up, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn is_up(&self) -> bool {
        self.up.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The path cache of a session: absolute folder path to its id, and whether
/// the folder tree has seeded it. Cloned, it is the same cache, so the
/// transfer workers and the session they came from forget together. The
/// lock is never held across an await.
#[derive(Clone, Default)]
struct PathCache(Arc<std::sync::Mutex<PathCacheState>>);

#[derive(Default)]
struct PathCacheState {
    ids: HashMap<String, String>,
    primed: bool,
}

impl PathCache {
    fn state(&self) -> std::sync::MutexGuard<'_, PathCacheState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get(&self, path: &str) -> Option<String> {
        self.state().ids.get(path).cloned()
    }

    fn insert(&self, path: String, id: String) {
        self.state().ids.insert(path, id);
    }

    /// Forget `path` and everything under it.
    fn forget_subtree(&self, path: &str) {
        super::forget_cached_subtree(&mut self.state().ids, path);
    }

    fn clear(&self) {
        let mut state = self.state();
        state.ids.clear();
        state.primed = false;
    }

    /// Whether the caller is the one to seed the cache from the folder tree
    /// (once per session, whichever worker asks first).
    fn claim_priming(&self) -> bool {
        !std::mem::replace(&mut self.state().primed, true)
    }
}

/// Read `len` bytes at `offset` of the open local file, for one upload part.
async fn read_part(
    file: &tokio::sync::Mutex<tokio::fs::File>,
    offset: u64,
    len: u64,
) -> Result<Bytes, ProviderError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = file.lock().await;
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(ProviderError::IoError)?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).await.map_err(|e| {
        ProviderError::TransferFailed(format!(
            "The local file became shorter while it was being uploaded: {e}"
        ))
    })?;
    Ok(Bytes::from(buf))
}

#[async_trait]
impl StorageProvider for DosyaProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Dosya
    }

    fn display_name(&self) -> String {
        if self.workspace_name.is_empty() {
            "Dosya".to_string()
        } else {
            format!("Dosya ({})", self.workspace_name)
        }
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        (self.connected && !self.workspace_id.is_empty())
            .then(|| serde_json::json!(["dosya", self.workspace_id]).to_string())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.forget_session();
        let resp = self
            .send(Method::GET, "/workspaces", None, false, true)
            .await
            .map_err(|e| match e {
                ProviderError::NetworkError(m) => ProviderError::ConnectionFailed(m),
                other => other,
            })?;
        let answer: WorkspacesResponse = Self::json(resp, "Dosya workspaces").await?;
        let choices = || {
            answer
                .workspaces
                .iter()
                .map(|w| format!("{} ({})", w.id, w.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let workspace = match &self.config.workspace_id {
            Some(wanted) => answer
                .workspaces
                .iter()
                .find(|w| &w.id == wanted)
                .cloned()
                .ok_or_else(|| {
                    ProviderError::InvalidConfig(format!(
                        "This Dosya API key does not reach workspace {wanted}; it reaches: {}",
                        choices()
                    ))
                })?,
            None => match answer.workspaces.as_slice() {
                [only] => only.clone(),
                [] => {
                    return Err(ProviderError::PermissionDenied(
                        "This Dosya API key reaches no workspace".into(),
                    ))
                }
                _ => {
                    return Err(ProviderError::InvalidConfig(format!(
                        "This Dosya API key reaches several workspaces: set the Workspace ID of the profile to one of {}",
                        choices()
                    )))
                }
            },
        };
        self.workspace_id = workspace.id;
        self.workspace_name = workspace.name;
        self.account_email = answer.user_email.filter(|e| !e.is_empty());
        self.paths.clear();
        self.connected = true;
        self.current_path = "/".into();
        if let Some(initial) = self.config.initial_path.clone() {
            // As given: a name of spaces is a folder too.
            if !initial.is_empty() && initial != "/" {
                if let Err(e) = self.cd(&initial).await {
                    // Refused as a whole: a session left open here would
                    // answer from the root of the workspace.
                    self.forget_session();
                    return Err(super::start_folder_error(&initial, e));
                }
            }
        }
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.forget_session();
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        let folder = self.folder_id_checked(&abs).await?;
        let listing = match self.list_folder(folder.as_deref(), None, false).await {
            Ok(listing) if listing.is_at(&abs) => listing,
            Err(e) if folder.is_none() || !matches!(e, ProviderError::NotFound(_)) => {
                return Err(e);
            }
            _ => {
                // The cached id is gone, or its folder is at another path
                // now: forget it and walk once more, the folders above it
                // included.
                self.forget_folder(&abs);
                let folder = self.folder_id_fresh(&abs).await?;
                self.list_folder(folder.as_deref(), None, false).await?
            }
        };
        let mut entries = Vec::with_capacity(listing.folders.len() + listing.files.len());
        for row in &listing.folders {
            if !listable_name(&row.name) {
                continue;
            }
            let child = Self::join_path(&abs, &row.name);
            self.paths.insert(child.clone(), row.id.clone());
            entries.push(Self::folder_entry(row, child));
        }
        for row in &listing.files {
            if listable_name(&row.name) {
                entries.push(Self::file_entry(row, Self::join_path(&abs, &row.name)));
            }
        }
        Ok(entries)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        self.folder_id_checked(&abs).await?;
        self.current_path = abs;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path != "/" {
            self.current_path = Self::split_path(&self.current_path).0;
        }
        Ok(())
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(remote_path);
        let file = self.lookup_file(&abs).await?;
        let (size, resp) = self.open_whole(&abs, file).await?;
        Self::save_body(resp, local_path, size, &abs, on_progress).await
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(remote_path);
        let file = self.lookup_file(&abs).await?;
        if file.size_bytes > MAX_DOWNLOAD_TO_BYTES {
            return Err(ProviderError::TransferFailed(format!(
                "File too large ({:.1} MB) for in-memory download",
                file.size_bytes as f64 / 1_048_576.0
            )));
        }
        let (size, resp) = self.open_whole(&abs, file).await?;
        let data = response_bytes_with_limit(resp, MAX_DOWNLOAD_TO_BYTES).await?;
        if data.len() as u64 != size {
            return Err(not_the_listed_size(&abs, data.len() as u64, size));
        }
        Ok(data)
    }

    fn supports_resume(&self) -> bool {
        true
    }

    fn finish_was_in_flight(&self) -> bool {
        self.finish.is_up()
    }

    fn forget_finish(&mut self) {
        self.finish.lower();
    }

    fn abort_after_finish_is_unsafe(&self) -> bool {
        true
    }

    fn set_finish_dispatch_signal(&mut self, signal: Option<Arc<std::sync::atomic::AtomicBool>>) {
        *self.finish.caller.lock().unwrap_or_else(|e| e.into_inner()) = signal;
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(remote_path);
        let mut file = self.lookup_file(&abs).await?;
        let progress = on_progress.map(|report| Arc::new(std::sync::Mutex::new(report)));
        let mut looked_again = false;
        loop {
            let url = self.download_grant(&file.id, None, &abs).await?;
            let source = super::atomic_write::ResumeSource::new(
                "dosya",
                &self.api_base,
                &self.workspace_id,
                &file.id,
            );
            let listed = file.size_bytes;
            let other_size = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let on_progress = progress.clone().map(|report| {
                Box::new(move |done: u64, total: u64| {
                    let report = report.lock().unwrap_or_else(|e| e.into_inner());
                    report(done, total);
                }) as Box<dyn Fn(u64, u64) + Send>
            });
            let result = super::resume_http_download_sized(
                local_path,
                local_path,
                &source,
                Some(listed),
                |range| {
                    // The presigned URL alone: no key, no workspace hint.
                    let mut req = self.client.get(url.clone());
                    if let Some(range) = range {
                        req = req.header(reqwest::header::RANGE, range);
                    }
                    let (what, other_size) = (abs.clone(), Arc::clone(&other_size));
                    async move {
                        let resp = req.send().await.map_http_err(|e| {
                            ProviderError::NetworkError(e.without_url().to_string())
                        })?;
                        // The whole file or the rest of it: both give the
                        // size of the whole, which must be the listed one. A
                        // whole file sent without its length is counted as it
                        // is written.
                        let whole =
                            matches!(resp.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT)
                                .then(|| {
                                    super::multi_thread::RangeSourceFingerprint::of_answer(&resp)
                                })
                                .flatten()
                                .map(|answer| answer.size());
                        match whole {
                            Some(sent) if sent != listed => {
                                other_size.store(true, std::sync::atomic::Ordering::SeqCst);
                                Err(not_the_listed_size(&what, sent, listed))
                            }
                            _ => Ok(resp),
                        }
                    }
                },
                on_progress,
            )
            .await;
            match result {
                Err(refusal)
                    if !looked_again && other_size.load(std::sync::atomic::Ordering::SeqCst) =>
                {
                    file = self.changed_since(&abs, &file, refusal).await?;
                    looked_again = true;
                }
                done => return done,
            }
        }
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use tokio::io::AsyncReadExt;
        // What the upload before this one left.
        self.finish.lower();
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(remote_path);
        let (parent, name) = Self::split_path(&abs);
        if let Some(refusal) = name_refusal(&name, false) {
            return Err(ProviderError::InvalidPath(refusal));
        }
        let (source, mut file) =
            super::upload_source::UploadSource::observe_open(local_path).await?;
        let size = source.size();
        if size == 0 {
            return Err(ProviderError::NotSupported(format!(
                "Dosya does not store empty files, so '{name}' (0 bytes) was not uploaded"
            )));
        }
        // A cached id of a folder moved since would store the upload as a
        // new version of another file, in the folder that moved.
        let folder = self.folder_id_fresh(&parent).await?;
        let mtime = unix_mtime(source.modified());
        let mime = mime_guess::from_path(&name)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        let init_body = serde_json::json!({
            "workspace_id": self.workspace_id,
            "file_name": name,
            "file_size": size,
            "mime_type": mime,
            "folder_id": folder,
        });
        let init = self.init_upload(&parent, init_body, &abs).await?;
        let session = init.session_id.clone();
        // From here a session holds one of the user's upload slots: it is
        // released on a failure, and on a cancel that drops this future.
        let release = self.session_release(&session);
        let progress = super::upload_progress::UploadProgress::new(on_progress, size);
        progress.start();

        let result: Result<(), ProviderError> = async {
            if let Some(stored) = init.file_name.as_deref().filter(|n| *n != name) {
                return Err(ProviderError::InvalidPath(format!(
                    "Dosya would store '{name}' as '{stored}', so it was not uploaded"
                )));
            }
            match &init.resumable {
                None => {
                    if size > SINGLE_PUT_MAX {
                        return Err(ProviderError::ServerError(format!(
                            "{abs}: Dosya offered one request for {size} bytes, above its own 50 MiB limit"
                        )));
                    }
                    let mut data = Vec::with_capacity(size as usize);
                    (&mut file)
                        .take(size + 1)
                        .read_to_end(&mut data)
                        .await
                        .map_err(ProviderError::IoError)?;
                    source.ensure_size(data.len() as u64, &abs)?;
                    source.ensure_handle_unchanged(&file, &abs).await?;
                    self.put_whole(&session, Bytes::from(data), mtime, &progress, &abs)
                        .await
                }
                Some(layout) => {
                    let (part_size, total_parts) = (layout.part_size, layout.total_parts);
                    if part_size == 0
                        || total_parts == 0
                        || part_size > PART_MAX
                        || part_size.saturating_mul(total_parts - 1) >= size
                        || size > part_size.saturating_mul(total_parts)
                    {
                        return Err(ProviderError::ServerError(format!(
                            "{abs}: Dosya proposed {total_parts} parts of {part_size} bytes for {size} bytes, which was not used"
                        )));
                    }
                    self.put_parts(
                        &session,
                        &source,
                        &tokio::sync::Mutex::new(file),
                        part_size,
                        total_parts,
                        &progress,
                        &abs,
                    )
                    .await
                }
            }
        }
        .await;
        if !matches!(&result, Err(e) if super::was_applied(e)) {
            self.finish.lower();
        }
        match result {
            Ok(()) => {
                release.disarm();
                progress.complete();
                Ok(())
            }
            // The session may still complete: deleting it could undo an upload
            // that landed.
            Err(e) if super::was_applied(&e) => {
                release.disarm();
                Err(e)
            }
            Err(e) => {
                release.now().await;
                Err(e)
            }
        }
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        if abs == "/" {
            return Err(ProviderError::AlreadyExists("/".into()));
        }
        let (parent, name) = Self::split_path(&abs);
        if let Some(refusal) = name_refusal(&name, true) {
            return Err(ProviderError::InvalidPath(refusal));
        }
        let parent_id = self.folder_id_fresh(&parent).await?;
        let body = serde_json::json!({
            "workspace_id": self.workspace_id,
            "parent_id": parent_id,
            "name": name,
        });
        let resp = self
            .send(Method::POST, "/folders", Some(&body), false, false)
            .await?;
        if resp.status() == StatusCode::CONFLICT {
            // Created by someone else between the two: adopt it.
            if let Ok(Item::Folder(_)) = self.lookup(&abs).await {
                return Err(ProviderError::AlreadyExists(abs));
            }
            return Err(Self::error_from(resp, &abs).await);
        }
        let created: FolderCreated = Self::json(resp, &abs).await?;
        self.paths.insert(abs.clone(), created.folder.id);
        if created.created_count == Some(0) {
            return Err(ProviderError::AlreadyExists(abs));
        }
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        let file = self.lookup_file_fresh(&abs).await?;
        self.delete_file_id(&file.id, false).await
    }

    fn purges_live_path(&self) -> bool {
        true
    }

    /// Trash and purge in one request (`permanent=1`), for a file or a
    /// folder. A path already sent to the trash is looked up among the trash
    /// roots, and purged only when exactly one of them says it was there.
    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        self.purge_path(path, None).await
    }

    /// The id of what each path names now, for a purge after its delete
    /// (`None` where nothing is there).
    async fn capture_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            if !self.connected {
                out.push(Err(ProviderError::NotConnected));
                continue;
            }
            let abs = self.resolve_path(path);
            out.push(match self.lookup_fresh(&abs).await {
                Ok(Item::File(file)) => Ok(Some(file.id)),
                Ok(Item::Folder(folder)) => Ok(Some(folder.id)),
                Ok(Item::Root) | Err(ProviderError::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            });
        }
        out
    }

    /// With an identity, purges only the trash root with that id and the
    /// path's name. The call comes after the delete that trashed it, so an
    /// item with that id found live was restored since, and it is kept.
    async fn delete_permanent_with_identity(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        self.purge_path(path, identity).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        let Item::Folder(folder) = self.lookup_fresh(&abs).await? else {
            return Err(ProviderError::InvalidPath(format!(
                "'{abs}' is not a folder"
            )));
        };
        // Empty by the id about to be trashed, not by what a listing of the
        // path finds: the two are the same folder only while nothing moved.
        let inside = self.list_folder(Some(&folder.id), None, false).await?;
        let entries = inside.files.len() + inside.folders.len();
        if entries > 0 {
            return Err(super::directory_not_empty(&abs, entries));
        }
        self.delete_folder_id(&folder.id, false).await?;
        self.forget_folder(&abs);
        Ok(())
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        // A whole tree goes to the trash: a folder id cached before another
        // client moved a folder on the way would name another tree.
        let Item::Folder(folder) = self.lookup_fresh(&abs).await? else {
            return Err(ProviderError::InvalidPath(format!(
                "'{abs}' is not a folder"
            )));
        };
        // The folder goes to the trash with everything under it.
        self.delete_folder_id(&folder.id, false).await?;
        self.forget_folder(&abs);
        Ok(())
    }

    /// Dosya's rename refuses a taken name and there is no call that replaces
    /// a file with another, so the old one is set aside, as on kDrive.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let (from, to) = (self.resolve_path(from), self.resolve_path(to));
        super::replace_by_setting_aside_within(self, &from, &to, name_max_chars).await
    }

    /// No: the name is empty for a moment (see [`Self::replace`]).
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    fn replace_sets_aside(&self) -> bool {
        true
    }

    /// One request for a rename, a move, or both: the server allows one live
    /// name per folder, so a move then a rename could collide on the current
    /// name. A taken destination is refused (409), never replaced.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let from_abs = self.resolve_path(from);
        let to_abs = self.resolve_path(to);
        if from_abs == "/" {
            return Err(ProviderError::PermissionDenied(
                "The Dosya workspace root cannot be renamed".into(),
            ));
        }
        if from_abs == to_abs {
            return Ok(());
        }
        let (from_parent, from_name) = Self::split_path(&from_abs);
        let (to_parent, to_name) = Self::split_path(&to_abs);
        let item = self.lookup_fresh(&from_abs).await?;
        let folder = matches!(item, Item::Folder(_));
        if let Some(refusal) = name_refusal(&to_name, folder) {
            return Err(ProviderError::InvalidPath(refusal));
        }
        let same_parent = from_parent == to_parent;
        let to_parent_id = if same_parent {
            None
        } else {
            self.folder_id_fresh(&to_parent).await?
        };
        match item {
            Item::File(file) => {
                let id = urlencoding::encode(&file.id).into_owned();
                if same_parent {
                    let body = serde_json::json!({ "name": to_name });
                    let resp = self
                        .send(
                            Method::PUT,
                            &format!("/files/{id}/rename"),
                            Some(&body),
                            true,
                            false,
                        )
                        .await?;
                    return Self::expect_ok(resp, &to_abs).await;
                }
                let body = serde_json::json!({ "folder_id": to_parent_id, "name": to_name });
                let resp = self
                    .send(
                        Method::PUT,
                        &format!("/files/{id}/move"),
                        Some(&body),
                        true,
                        false,
                    )
                    .await?;
                let reply: NameReply = Self::json(resp, &to_abs).await?;
                let took = self
                    .move_took_name(
                        reply.name.as_deref(),
                        &file.id,
                        to_parent_id.as_deref(),
                        &from_name,
                        &to_name,
                        &to_abs,
                    )
                    .await?;
                if !took {
                    // A server that ignores `name` on a move kept the old one.
                    if let Err(why) = self.rename_file_id(&file.id, &to_name, &to_abs).await {
                        return self
                            .undo_move(
                                &file.id,
                                false,
                                &from_abs,
                                to_parent_id.as_deref(),
                                &to_abs,
                                why,
                            )
                            .await;
                    }
                }
                Ok(())
            }
            Item::Folder(row) => {
                let id = urlencoding::encode(&row.id).into_owned();
                if same_parent {
                    let body = serde_json::json!({ "name": to_name });
                    let resp = self
                        .send(
                            Method::PUT,
                            &format!("/folders/{id}/rename"),
                            Some(&body),
                            true,
                            false,
                        )
                        .await?;
                    Self::expect_ok(resp, &to_abs).await?;
                } else {
                    let body = serde_json::json!({ "parent_id": to_parent_id, "name": to_name });
                    let resp = self
                        .send(
                            Method::PUT,
                            &format!("/folders/{id}/move"),
                            Some(&body),
                            true,
                            false,
                        )
                        .await?;
                    let reply: NameReply = Self::json(resp, &to_abs).await?;
                    // The folder has left `from_abs` whatever follows.
                    self.forget_folder(&from_abs);
                    let took = self
                        .move_took_name(
                            reply.name.as_deref(),
                            &row.id,
                            to_parent_id.as_deref(),
                            &from_name,
                            &to_name,
                            &to_abs,
                        )
                        .await?;
                    if !took {
                        // A server that ignores `name` on a move kept the old one.
                        let body = serde_json::json!({ "name": to_name });
                        let path = format!("/folders/{id}/rename");
                        let renamed = match self
                            .send(Method::PUT, &path, Some(&body), true, false)
                            .await
                        {
                            Ok(resp) => Self::expect_ok(resp, &to_abs).await,
                            Err(e) => Err(e),
                        };
                        if let Err(why) = renamed {
                            self.undo_move(
                                &row.id,
                                true,
                                &from_abs,
                                to_parent_id.as_deref(),
                                &to_abs,
                                why,
                            )
                            .await?;
                        }
                    }
                }
                self.forget_folder(&from_abs);
                self.forget_folder(&to_abs);
                self.paths.insert(to_abs, row.id);
                Ok(())
            }
            Item::Root => unreachable!("the root was refused above"),
        }
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        match self.lookup(&abs).await? {
            Item::Root => Ok(RemoteEntry::directory("/".into(), "/".into())),
            Item::Folder(row) => Ok(Self::folder_entry(&row, abs)),
            Item::File(row) => Ok(Self::file_entry(&row, abs)),
        }
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        Ok(self.stat(path).await?.size)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resp = self
            .send(
                Method::GET,
                &format!("/workspaces/{}", self.ws()),
                None,
                false,
                true,
            )
            .await?;
        Self::expect_ok(resp, "Dosya workspace").await
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!(
            "Dosya REST API ({}), workspace {} ({})",
            DOSYA_API_HOST, self.workspace_name, self.workspace_id
        ))
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    /// A server-side copy of one file (the API copies files, not folders).
    /// Onto a taken name the copy lands under a temporary name, the old file
    /// goes to the trash, and the copy takes its name: a failed copy leaves
    /// the old file where it was, and a failed swap puts it back.
    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let from_abs = self.resolve_path(from);
        let to_abs = self.resolve_path(to);
        // Both ends by a walk that never reads the cache: a cached id of a
        // folder moved since would copy another file, or write the copy (and
        // trash the file in its way) in the folder that moved.
        let source = match self.lookup_fresh(&from_abs).await? {
            Item::File(file) => file,
            _ => {
                return Err(ProviderError::NotSupported(
                    "Dosya copies files server-side, not folders".into(),
                ))
            }
        };
        if from_abs == to_abs {
            // A copy onto itself: the overwrite below would send the file and
            // its version history to the trash for a copy of the same bytes.
            return Ok(());
        }
        let (to_parent, to_name) = Self::split_path(&to_abs);
        if let Some(refusal) = name_refusal(&to_name, false) {
            return Err(ProviderError::InvalidPath(refusal));
        }
        let parent_id = self.folder_id_fresh(&to_parent).await?;
        let existing = self.copy_target(parent_id.as_deref(), &to_abs).await?;
        match existing {
            None => {
                let copy = self
                    .copy_file_id(&source.id, parent_id.as_deref(), &to_name, &to_abs)
                    .await?;
                super::copy_stop::finish_anyway(self.settle_free_copy(
                    &to_parent,
                    parent_id.as_deref(),
                    &copy,
                    &to_abs,
                ))
                .await?;
            }
            Some(old) => {
                let temp = temp_copy_name(&to_name);
                let copy = self
                    .copy_file_id(&source.id, parent_id.as_deref(), &temp, &to_abs)
                    .await?;
                // The swap ends even when Stop is pressed: cut in the middle
                // it would leave no file under the name.
                super::copy_stop::finish_anyway(async {
                    // The copy took its time: only a file still under the
                    // name asked, in the folder still at that path, is the
                    // one to replace. One moved meanwhile, alone or with its
                    // folder, is someone's file at another path.
                    let there = match self.is_folder_still(&to_parent, parent_id.as_deref()).await {
                        Ok(true) => self.is_named(&old.id, parent_id.as_deref(), &to_name).await,
                        Ok(false) => Err(ProviderError::Other(folder_moved(&to_parent))),
                        Err(e) => Err(e),
                    };
                    if !matches!(there, Ok(true)) {
                        self.place_copy(there, parent_id.as_deref(), &copy, &temp, &to_abs)
                            .await?;
                        return self
                            .settle_free_copy(&to_parent, parent_id.as_deref(), &copy, &to_abs)
                            .await;
                    }
                    let trash = self.delete_file_id(&old.id, false).await;
                    let trashed = trash.is_ok();
                    let swapped = match trash {
                        Ok(()) => self.rename_file_id(&copy, &to_name, &to_abs).await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = swapped {
                        self.undo_overwrite(
                            parent_id.as_deref(),
                            &to_abs,
                            &temp,
                            &copy,
                            &old.id,
                            trashed,
                            e,
                        )
                        .await?;
                    }
                    self.settle_replacing_copy(&to_parent, parent_id.as_deref(), &to_abs)
                        .await
                })
                .await?;
            }
        }
        Ok(())
    }

    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        ProviderTransferExecutorKind::HttpClonePool
    }

    fn transfer_executor_max_sessions(&self) -> u16 {
        DOSYA_TRANSFER_MAX_SESSIONS
    }

    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        Ok(Box::new(self.clone_worker()))
    }

    /// The same hints as the static table in `agent_session`: the parts of
    /// an upload are the server's layout, sent inside `upload`, so no
    /// multipart is offered to the transfer engine.
    fn transfer_optimization_hints(&self) -> TransferOptimizationHints {
        crate::agent_session::default_transfer_optimization_hints_for_provider(ProviderType::Dosya)
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resp = self
            .send(
                Method::GET,
                &format!("/workspaces/{}", self.ws()),
                None,
                false,
                true,
            )
            .await?;
        let answer: WorkspaceResponse = Self::json(resp, "Dosya quota").await?;
        let storage = answer.storage;
        let free = storage
            .free
            .as_ref()
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or_else(|| storage.total.saturating_sub(storage.used));
        Ok(StorageInfo {
            used: storage.used,
            total: storage.total,
            free,
            versioning_bytes: None,
        })
    }

    /// One window of a file, for `hashsum`, archive listings and previews:
    /// the presigned URL takes a `Range`, the API does not serve the bytes.
    async fn read_range(
        &mut self,
        path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset
            .checked_add(len - 1)
            .ok_or_else(|| ProviderError::Other("read_range end overflows u64".to_string()))?;
        let abs = self.resolve_path(path);
        let file = self.lookup_file(&abs).await?;
        let url = self.download_grant(&file.id, None, &abs).await?;
        let resp = self
            .fetch_grant(&url, Some(&format!("bytes={offset}-{end}")))
            .await?;
        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "{abs}: Dosya storage answered HTTP {}",
                resp.status().as_u16()
            )));
        }
        super::ranged_read_window(resp, offset, len, "Dosya range read", &abs).await
    }

    fn supports_checksum(&self) -> bool {
        true
    }

    /// The SHA-256 Dosya stored for a file uploaded in one request; nothing
    /// for a file uploaded in parts, which has none.
    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut out = HashMap::new();
        if let Some(hash) = entry.metadata.get("sha256") {
            out.insert("sha256".to_string(), hash.clone());
        }
        Ok(out)
    }

    fn supports_find(&self) -> bool {
        true
    }

    /// The workspace search (`GET /api/search`, a name substring) for a plain
    /// word, kept to what is under `path`. The listings are walked instead
    /// for a glob, for text the search reads in its own way (`ext:pdf`, the
    /// spaces around a word), and when the results do not end within
    /// [`SEARCH_MAX_PAGES`]: a cut result never passes for a whole one.
    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if pattern.is_empty()
            || pattern.trim() != pattern
            || pattern.contains(['*', '?', '[', ']', '{', '}', '\\', ':'])
        {
            return super::find_by_walk(self, path, pattern).await;
        }
        let root = self.resolve_path(path);
        let folder_paths = Self::tree_paths(&self.folder_tree().await?);
        let under = |p: &str| root == "/" || p.starts_with(&format!("{root}/"));
        // A row that does not say its folder is not one of the root.
        let parent_path = |parent: &Option<Option<String>>| match stated_parent(parent)? {
            None => Some("/".to_string()),
            Some(id) => folder_paths.get(id).cloned(),
        };
        let mut found = Vec::new();
        for page in 1..=SEARCH_MAX_PAGES {
            let query = format!(
                "/search?workspace_id={}&q={}&page={page}&per_page={SEARCH_PER_PAGE}",
                self.ws(),
                urlencoding::encode(pattern)
            );
            let resp = self.send(Method::GET, &query, None, false, true).await?;
            let results: SearchResponse = Self::json(resp, "Dosya search").await?;
            for row in &results.folders {
                if let Some(parent) = parent_path(&row.parent_id) {
                    let p = Self::join_path(&parent, &row.name);
                    if listable_name(&row.name)
                        && under(&p)
                        && super::matches_find_pattern(&row.name, pattern)
                    {
                        found.push(Self::folder_entry(row, p));
                    }
                }
            }
            for row in &results.files {
                if let Some(parent) = parent_path(&row.folder_id) {
                    let p = Self::join_path(&parent, &row.name);
                    if listable_name(&row.name)
                        && under(&p)
                        && super::matches_find_pattern(&row.name, pattern)
                    {
                        found.push(Self::file_entry(row, p));
                    }
                }
            }
            // Without `pagination` a full page is taken to have another one.
            let more = match &results.pagination {
                Some(pagination) => pagination.has_more,
                None => results.files.len().max(results.folders.len()) >= SEARCH_PER_PAGE as usize,
            };
            if found.len() >= super::FIND_RESULT_LIMIT || !more {
                found.truncate(super::FIND_RESULT_LIMIT);
                return Ok(found);
            }
        }
        super::find_by_walk(self, path, pattern).await
    }

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: true,
            supports_password: true,
            supports_permissions: false,
            available_permissions: Vec::new(),
            supports_list_links: true,
            supports_revoke: true,
            max_expiration_secs: None,
        }
    }

    /// A link to a file or a folder, with the expiry and the password asked.
    /// The workspace may cap the expiry: the date returned is the one the
    /// server set, not the one asked. When an expiry was asked, a link that
    /// comes back without one, with one later than asked (beyond
    /// [`SHARE_EXPIRY_SLACK_SECS`]) or with one already past is revoked and
    /// the call fails: a link never outlives what was asked in silence.
    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let options = options.checked(&self.share_link_capabilities())?;
        if let Some(password) = &options.password {
            if password.chars().count() < SHARE_PASSWORD_MIN_CHARS {
                return Err(ProviderError::InvalidConfig(format!(
                    "A Dosya share link password holds at least {SHARE_PASSWORD_MIN_CHARS} characters"
                )));
            }
        }
        let abs = self.resolve_path(path);
        // A link opens the item to anyone holding it: found where it is now.
        let (route, id) = match self.lookup_fresh(&abs).await? {
            Item::File(f) => ("files", f.id),
            Item::Folder(f) => ("folders", f.id),
            Item::Root => {
                return Err(ProviderError::InvalidPath(
                    "The workspace root cannot be shared".into(),
                ))
            }
        };
        let mut body = serde_json::Map::new();
        let mut asked_until = None;
        if let Some(secs) = options.expires_in_secs {
            let now = chrono::Utc::now();
            let at = super::share_link_deadline(now, secs)?;
            asked_until = Some((now.timestamp(), at.timestamp()));
            body.insert("expires_at".into(), at.timestamp().into());
        }
        if let Some(password) = &options.password {
            body.insert("password".into(), password.clone().into());
        }
        let body = serde_json::Value::Object(body);
        // Not a refusal: a link may exist, without what was asked checked.
        let unconfirmed = |why: String| {
            super::applied_unconfirmed(format!(
                "the request for a share link of {abs} was sent, but {why}: a link may exist, so check the share links of the item, and remove one you do not want, before trying again"
            ))
        };
        let resp = self
            .send(
                Method::POST,
                &format!("/{route}/{}/share", urlencoding::encode(&id)),
                Some(&body),
                true,
                false,
            )
            .await
            .map_err(|e| match e {
                // The key could not be put in a header: nothing was sent.
                ProviderError::AuthenticationFailed(_) => e,
                e => unconfirmed(format!("no answer came ({e})")),
            })?;
        let status = resp.status();
        if status.is_server_error() {
            return Err(unconfirmed(format!(
                "Dosya answered HTTP {}",
                status.as_u16()
            )));
        }
        // A refusal may repeat the password it was sent.
        let sent: Vec<String> = options.password.iter().cloned().collect();
        let created: ShareCreated =
            Self::json_hiding(resp, &abs, &sent)
                .await
                .map_err(|e| match e {
                    // A success whose body was cut short or is not Dosya's.
                    ProviderError::Timeout
                    | ProviderError::TransferFailed(_)
                    | ProviderError::ParseError(_)
                        if status.is_success() =>
                    {
                        unconfirmed(format!("its answer could not be read ({e})"))
                    }
                    e => e,
                })?;
        let not_as_asked = asked_until
            .and_then(|(asked_at, until)| {
                share_expiry_refusal(created.link.expires_at, asked_at, until)
            })
            .or_else(|| {
                (options.password.is_some() && !created.link.is_password_protected)
                    .then(|| "without the password asked".to_string())
            });
        if let Some(why) = not_as_asked {
            let revoked = match created.link.id.as_deref() {
                Some(link) => self.revoke_link(link, &abs).await.is_ok(),
                None => false,
            };
            let state = if revoked {
                "so it was revoked"
            } else {
                "and it could not be revoked: remove it in Dosya"
            };
            return Err(ProviderError::ServerError(format!(
                "{abs}: Dosya made the share link {why}, {state}"
            )));
        }
        let url = created.link.url.filter(|u| !u.is_empty()).ok_or_else(|| {
            ProviderError::ServerError(format!("{abs}: Dosya made a share link without a URL"))
        })?;
        Ok(ShareLinkResult {
            url,
            password: None,
            expires_at: rfc3339(created.link.expires_at),
        })
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        Ok(self
            .item_links(&abs)
            .await?
            .into_iter()
            .filter_map(|link| {
                Some(ShareLinkInfo {
                    id: link.id?,
                    url: link.url.unwrap_or_default(),
                    created_at: rfc3339(link.created_at),
                    expires_at: rfc3339(link.expires_at),
                    password_protected: link.is_password_protected,
                    permissions: Some("view".into()),
                })
            })
            .collect())
    }

    /// Revoke every live link of the item.
    async fn remove_share_link(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        for link in self.item_links(&abs).await? {
            if let Some(id) = link.id {
                self.revoke_link(&id, &abs).await?;
            }
        }
        Ok(())
    }

    /// Revoke one link, after checking it belongs to the item at `path`.
    async fn remove_share_link_by_id(
        &mut self,
        path: &str,
        link_id: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        let links = self.item_links(&abs).await?;
        if !links.iter().any(|l| l.id.as_deref() == Some(link_id)) {
            return Err(ProviderError::NotFound(format!(
                "Share link {link_id} is not a live link of {abs}"
            )));
        }
        self.revoke_link(link_id, &abs).await
    }

    fn supports_versions(&self) -> bool {
        true
    }

    /// The versions Dosya keeps of a file (10 by default), the current one
    /// first. Ids are bound to the file (`<file id>:<version number>`).
    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolve_path(path);
        let file = self.lookup_file_fresh(&abs).await?;
        let listed = self.versions_of(&file.id, &abs).await?;
        let current = listed.current_version.or(file.current_version);
        let current_id = current.map(|n| super::bind_version_to_file(&file.id, &n.to_string()));
        let rows: Vec<FileVersion> = listed
            .versions
            .iter()
            .filter(|v| v.version_number > 0)
            .map(|v| FileVersion {
                id: super::bind_version_to_file(&file.id, &v.version_number.to_string()),
                modified: rfc3339(v.created_at),
                size: v.size_bytes,
                modified_by: v.uploader_name.clone(),
                deleted: false,
            })
            .collect();
        let entry = Self::file_entry(&file, abs.clone());
        super::versions_current_first(
            rows,
            |v| Some(&v.id) == current_id.as_ref(),
            || Some(super::current_version_of(&entry)),
            |v| super::version_time_millis(v.modified.as_deref()),
        )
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
        if version_id == super::CURRENT_VERSION_ID {
            return self.download(path, local_path, None).await;
        }
        let (abs, label, file) = self.version_target(path, version_id).await?;
        let listed = self.versions_of(&file.id, &abs).await?;
        let size = listed
            .versions
            .iter()
            .find(|v| v.version_number.to_string() == label)
            .map(|v| v.size_bytes)
            .ok_or_else(|| {
                ProviderError::NotFound(format!(
                    "Dosya no longer lists version {label} of {abs}: list its versions again"
                ))
            })?;
        let url = self.download_grant(&file.id, Some(&label), &abs).await?;
        let resp = self.fetch_grant(&url, None).await?;
        let what = format!("Version {label} of {abs}");
        super::require_whole_version_body(&resp, &what)?;
        Self::save_body(resp, local_path, size, &what, None).await
    }

    /// The version is copied forward as a new current version. The answer
    /// names the version it made, and the listing read again must show it.
    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if version_id == super::CURRENT_VERSION_ID {
            return Err(ProviderError::NotSupported(
                "This is the current version: it is the file itself".into(),
            ));
        }
        let selected = super::refuse_a_restore_that_changes_nothing(self, path, version_id).await?;
        let (abs, label, file) = self.version_target(path, version_id).await?;
        let number: u64 = label.parse().map_err(|_| {
            ProviderError::InvalidPath(format!(
                "{version_id} is not a version id listed for {abs}: list its versions again"
            ))
        })?;
        let body = serde_json::json!({ "version_number": number });
        let resp = self
            .send(
                Method::POST,
                &format!("/files/{}/versions/restore", urlencoding::encode(&file.id)),
                Some(&body),
                true,
                false,
            )
            .await
            .map_err(|e| super::sent_change_unconfirmed(e, &format!("the restore of {abs}")))?;
        if let Some(unknown) =
            super::gateway_left_unknown(resp.status(), &format!("the restore of {abs}"))
        {
            return Err(unknown);
        }
        let reply: RestoreReply = Self::json(resp, &abs).await?;
        let made = reply
            .version
            .map(|v| super::bind_version_to_file(&file.id, &v.to_string()));
        let preflight = selected.made_current(made);
        super::confirm_version_restored(self, &abs, Some(&preflight)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes as AxBytes;
    use axum::extract::{Path as AxPath, State};
    use axum::http::Uri;
    use axum::http::{HeaderMap, StatusCode as AxStatus};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post, put};
    use axum::Json;
    use std::sync::Mutex;

    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = DosyaProvider::new(DosyaConfig {
            api_key: SecretString::from("dos_test".to_string()),
            workspace_id: None,
            initial_path: None,
        });
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Dosya,
            "/opened",
            |path| provider.resolve_path(path),
        );
    }

    // ─── The double: an in-memory Dosya on 127.0.0.1:0, and a second origin
    // standing for the presigned storage. ───

    #[derive(Clone)]
    struct Folder {
        id: String,
        name: String,
        parent: Option<String>,
        deleted: bool,
    }

    #[derive(Clone)]
    struct File {
        id: String,
        name: String,
        folder: Option<String>,
        data: Vec<u8>,
        hash: Option<String>,
        deleted: bool,
        version: u64,
        versions: Vec<(u64, Vec<u8>)>,
        mtime: Option<String>,
    }

    #[derive(Clone)]
    struct Session {
        name: String,
        folder: Option<String>,
        size: u64,
        multipart: bool,
        parts: std::collections::BTreeMap<u64, Vec<u8>>,
        complete: bool,
    }

    #[derive(Default)]
    struct Fs {
        workspaces: Vec<(String, String)>,
        folders: Vec<Folder>,
        files: Vec<File>,
        sessions: HashMap<String, Session>,
        next: u64,
        /// Every request, as `METHOD /path?query`.
        log: Vec<String>,
        /// Files per listing page.
        per_page: usize,
        /// Above this an init answers a part layout.
        single_max: u64,
        part_size: u64,
        /// Inits answered `concurrent_upload_limit` before one goes through.
        busy_inits: u32,
        /// Requests answered 429 `Retry-After: 1` before the next one passes.
        throttle: u32,
        /// Answers 503 before the next one passes.
        unavailable: u32,
        /// Folders in the trash only because the one above them is.
        trashed_inside: Vec<String>,
        /// Passes a folder purge answers 202 `complete:false`.
        purge_passes: u32,
        /// The storage origin saw an `Authorization` header.
        storage_saw_auth: bool,
        /// The storage origin saw the workspace hint.
        storage_saw_hint: bool,
        storage_hits: u32,
        storage_base: String,
        /// Every Range header the storage origin saw.
        ranges: Vec<Option<String>>,
        /// The mtime header of each completed upload.
        mtimes: Vec<Option<String>>,
        /// Requests to the API without the bearer key.
        unauthenticated: u32,
        /// A broken server: answers part 2 before part 1 is stored.
        links: Vec<(String, String, bool)>,
        /// The body of each request for a new share link.
        share_requests: Vec<serde_json::Value>,
        /// `complete` calls answered 429 `Retry-After: 0` before one passes.
        throttle_complete: u32,
        /// The checksum the single PUT answers in place of the true one.
        stored_hash: Option<String>,
        /// The upload request that never answers: `single`, `part` or
        /// `complete`.
        stall: Option<&'static str>,
        /// Listings come without their `pagination` object.
        no_pagination: bool,
        /// The listing does not say the way to its folder.
        no_breadcrumbs: bool,
        /// Listings answer page 1 whatever page is asked.
        ignore_page: bool,
        /// Trash rows carry no `folder_id` / `parent_id` field at all.
        trash_rows_without_parent: bool,
        /// The `expires_at` a new share link comes back with, in place of
        /// the one asked.
        share_expiry: Option<serde_json::Value>,
        /// The refusal of a share, as its status and raw body.
        share_refusal: Option<(u16, String)>,
        /// What the created link says of its password, in place of the
        /// truth: a value, or nothing for `null`.
        share_protected: Option<serde_json::Value>,
        /// A move keeps the old name whatever `name` asks.
        move_ignores_name: bool,
        /// A move answers `{ok}` alone, without the `name` it applied.
        move_reply_without_name: bool,
        /// Runs as each API request arrives, before it is answered: a second
        /// client (or a late answer to a worker) acting meanwhile.
        on_request: Option<RequestHook>,
        /// `GET /files/<id>` and `/folders/<id>` answer the item without
        /// `deleted_at` / `is_deleted`, as an answer that does not say.
        bare_item_state: bool,
        /// `complete` answers this status, after storing the file or not.
        complete_answer: Option<(u16, bool)>,
        /// Listings say they have this many pages.
        stated_pages: Option<usize>,
        /// Folder purges that only trash the folder, and say so.
        purges_that_only_trash: u32,
        /// A copy ignores `name` and answers without the one it gave.
        copy_ignores_name: bool,
        /// Every search page says there is one more.
        search_never_ends: bool,
        /// A name search in a folder answers for the whole workspace.
        q_ignores_folder: bool,
        /// Tree and search rows do not say the folder they are in.
        rows_without_parent: bool,
        /// The storage holds only this many bytes of every file, and answers
        /// as if they were the whole of it.
        storage_cut: Option<usize>,
        /// The storage does not give the length of what it sends.
        storage_chunked: bool,
        /// The array left out of listing, tree and search answers.
        omit_array: Option<&'static str>,
    }

    type RequestHook = Arc<dyn Fn(&str, &mut Fs) + Send + Sync>;

    type Shared = Arc<Mutex<Fs>>;

    fn reply(status: u16, body: serde_json::Value) -> Response {
        (AxStatus::from_u16(status).unwrap(), Json(body)).into_response()
    }

    fn refused(status: u16, error: &str) -> Response {
        reply(status, serde_json::json!({ "ok": false, "error": error }))
    }

    impl Fs {
        fn id(&mut self, prefix: &str) -> String {
            self.next += 1;
            format!("{prefix}_{}", self.next)
        }
        fn folder_json(&self, f: &Folder) -> serde_json::Value {
            serde_json::json!({ "id": f.id, "name": f.name, "parent_id": f.parent,
                "created_at": 1_700_000_000,
                "is_trash_root": f.deleted && !self.trashed_inside.contains(&f.id) })
        }
        /// The way from the root to a folder, `[]` for the root.
        fn breadcrumbs(&self, folder: Option<&str>) -> serde_json::Value {
            let mut way = Vec::new();
            let mut at = folder;
            while let Some(f) = at.and_then(|id| self.folders.iter().find(|f| f.id == id)) {
                way.push(serde_json::json!({ "id": f.id, "name": f.name }));
                at = f.parent.as_deref();
            }
            way.reverse();
            way.into()
        }
        fn file_json(f: &File) -> serde_json::Value {
            serde_json::json!({ "id": f.id, "name": f.name, "size_bytes": f.data.len(),
                "folder_id": f.folder, "content_hash": f.hash, "current_version": f.version,
                "updated_at": 1_700_000_100.0, "mime_type": "application/octet-stream" })
        }
        fn without_array(&self, mut body: serde_json::Value) -> serde_json::Value {
            if let Some(name) = self.omit_array {
                body.as_object_mut().unwrap().remove(name);
            }
            body
        }
        fn live_file(&self, id: &str) -> Option<usize> {
            self.files.iter().position(|f| f.id == id)
        }
        /// The gate every API request passes: the key, then the scripted
        /// refusals.
        fn gate(&mut self, line: String, headers: &HeaderMap) -> Option<Response> {
            if let Some(hook) = self.on_request.clone() {
                hook(&line, self);
            }
            self.log.push(line);
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer dos_test")
            {
                self.unauthenticated += 1;
                return Some(refused(401, "Invalid or expired API key"));
            }
            if self.throttle > 0 {
                self.throttle -= 1;
                return Some(
                    (
                        AxStatus::TOO_MANY_REQUESTS,
                        [("retry-after", "1")],
                        Json(serde_json::json!({"ok": false, "error": "Too many requests"})),
                    )
                        .into_response(),
                );
            }
            if self.unavailable > 0 {
                self.unavailable -= 1;
                return Some(refused(503, "Service unavailable"));
            }
            None
        }
        fn store(
            &mut self,
            session: &Session,
            data: Vec<u8>,
            hash: Option<String>,
            mtime: Option<String>,
        ) {
            self.mtimes.push(mtime.clone());
            if let Some(file) = self
                .files
                .iter_mut()
                .find(|f| !f.deleted && f.name == session.name && f.folder == session.folder)
            {
                let old = std::mem::replace(&mut file.data, data);
                file.versions.push((file.version, old));
                file.version += 1;
                file.hash = hash;
                file.mtime = mtime;
                return;
            }
            let id = self.id("file");
            self.files.push(File {
                id,
                name: session.name.clone(),
                folder: session.folder.clone(),
                data,
                hash,
                deleted: false,
                version: 1,
                versions: Vec::new(),
                mtime,
            });
        }
    }

    fn without_parent(row: &mut serde_json::Value) {
        let row = row.as_object_mut().unwrap();
        row.remove("folder_id");
        row.remove("parent_id");
    }

    /// The query of a request, decoded (the `query` feature of axum is off).
    fn query(uri: &Uri) -> HashMap<String, String> {
        reqwest::Url::parse(&format!("http://double{uri}"))
            .map(|u| u.query_pairs().into_owned().collect())
            .unwrap_or_default()
    }

    fn line(method: &str, path: &str, q: &HashMap<String, String>) -> String {
        let mut keys: Vec<_> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
        keys.sort();
        if keys.is_empty() {
            format!("{method} {path}")
        } else {
            format!("{method} {path}?{}", keys.join("&"))
        }
    }

    async fn workspaces(State(s): State<Shared>, h: HeaderMap) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate("GET /api/workspaces".into(), &h) {
            return r;
        }
        let list: Vec<_> = fs
            .workspaces
            .iter()
            .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
            .collect();
        reply(
            200,
            serde_json::json!({ "ok": true, "workspaces": list, "user_email": "me@example.com" }),
        )
    }

    async fn workspace(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("GET /api/workspaces/{id}"), &h) {
            return r;
        }
        reply(
            200,
            serde_json::json!({ "ok": true,
            "storage": { "used": 1024, "total": 5_368_709_120u64, "free": 4_000_000_000u64 } }),
        )
    }

    async fn tree(State(s): State<Shared>, h: HeaderMap, uri: Uri) -> Response {
        let q = query(&uri);
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(line("GET", "/api/folders/tree", &q), &h) {
            return r;
        }
        let mut rows: Vec<_> = fs
            .folders
            .iter()
            .filter(|f| !f.deleted)
            .map(|f| fs.folder_json(f))
            .collect();
        if fs.rows_without_parent {
            rows.iter_mut().for_each(without_parent);
        }
        let body = serde_json::json!({ "ok": true, "folders": rows });
        reply(200, fs.without_array(body))
    }

    async fn list(State(s): State<Shared>, h: HeaderMap, uri: Uri) -> Response {
        let q = query(&uri);
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(line("GET", "/api/files", &q), &h) {
            return r;
        }
        let trash = q.get("deleted").is_some_and(|d| d == "1");
        let folder = q.get(if trash { "folder" } else { "folder_id" }).cloned();
        let name = q.get("q").map(|n| n.to_lowercase());
        let anywhere = name.is_some() && fs.q_ignores_folder;
        let matches = |n: &str| name.as_ref().is_none_or(|q| n.to_lowercase().contains(q));
        let folders: Vec<_> = fs
            .folders
            .iter()
            .filter(|f| {
                f.deleted == trash && (trash && folder.is_none() || anywhere || f.parent == folder)
            })
            .filter(|f| matches(&f.name))
            .map(|f| fs.folder_json(f))
            .collect();
        let files: Vec<_> = fs
            .files
            .iter()
            .filter(|f| {
                f.deleted == trash && (trash && folder.is_none() || anywhere || f.folder == folder)
            })
            .filter(|f| matches(&f.name))
            .collect();
        let per = fs.per_page.max(1);
        let page: usize = if fs.ignore_page {
            1
        } else {
            q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1)
        };
        let total_pages = fs
            .stated_pages
            .unwrap_or_else(|| files.len().div_ceil(per).max(1));
        let mut rows: Vec<_> = files
            .iter()
            .skip((page - 1) * per)
            .take(per)
            .map(|f| Fs::file_json(f))
            .collect();
        let mut folders = folders;
        if trash && fs.trash_rows_without_parent {
            rows.iter_mut()
                .chain(folders.iter_mut())
                .for_each(without_parent);
        }
        // Folders come whole on every page, as the API sends them.
        let mut body = serde_json::json!({ "ok": true, "folders": folders, "files": rows,
            "pagination": { "page": page, "per_page": per, "total_files": files.len(), "total_pages": total_pages } });
        if fs.no_pagination {
            body.as_object_mut().unwrap().remove("pagination");
        }
        if !fs.no_breadcrumbs {
            body["breadcrumbs"] = fs.breadcrumbs(folder.as_deref());
        }
        reply(200, fs.without_array(body))
    }

    async fn create_folder(
        State(s): State<Shared>,
        h: HeaderMap,
        Json(b): Json<serde_json::Value>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate("POST /api/folders".into(), &h) {
            return r;
        }
        let name = b["name"].as_str().unwrap().to_string();
        let parent = b["parent_id"].as_str().map(str::to_string);
        if let Some(f) = fs
            .folders
            .iter()
            .find(|f| !f.deleted && f.name == name && f.parent == parent)
        {
            return reply(
                201,
                serde_json::json!({ "ok": true, "folder": { "id": f.id }, "created_count": 0 }),
            );
        }
        let id = fs.id("fld");
        fs.folders.push(Folder {
            id: id.clone(),
            name,
            parent,
            deleted: false,
        });
        reply(
            201,
            serde_json::json!({ "ok": true, "folder": { "id": id }, "created_count": 1 }),
        )
    }

    async fn init(
        State(s): State<Shared>,
        h: HeaderMap,
        Json(b): Json<serde_json::Value>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate("POST /api/upload/init".into(), &h) {
            return r;
        }
        if fs.busy_inits > 0 {
            fs.busy_inits -= 1;
            let mut busy = serde_json::json!({ "ok": false,
                "error": "You have 5 uploads in progress. Wait for them to finish before starting more.",
                "max_concurrent_uploads": 5 });
            // The code comes under either name.
            let name = ["code", "error_code"][fs.busy_inits as usize % 2];
            busy[name] = "concurrent_upload_limit".into();
            return reply(400, busy);
        }
        let size = b["file_size"].as_u64().unwrap_or(0);
        if size == 0 {
            return refused(400, "Empty files cannot be uploaded");
        }
        let sid = fs.id("upl");
        let multipart = size > fs.single_max;
        let part = fs.part_size;
        fs.sessions.insert(
            sid.clone(),
            Session {
                name: b["file_name"].as_str().unwrap().to_string(),
                folder: b["folder_id"].as_str().map(str::to_string),
                size,
                multipart,
                parts: Default::default(),
                complete: false,
            },
        );
        let resumable = multipart
            .then(|| serde_json::json!({ "part_size": part, "total_parts": size.div_ceil(part) }));
        reply(
            201,
            serde_json::json!({ "ok": true, "session_id": sid,
            "file_name": b["file_name"], "resumable": resumable }),
        )
    }

    async fn put_single(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(sid): AxPath<String>,
        body: AxBytes,
    ) -> Response {
        let stall = {
            let mut fs = s.lock().unwrap();
            if let Some(r) = fs.gate(format!("PUT /api/upload/{sid}"), &h) {
                return r;
            }
            fs.stall == Some("single")
        };
        if stall {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        let mut fs = s.lock().unwrap();
        let Some(session) = fs.sessions.get(&sid).cloned() else {
            return refused(404, "Upload session not found");
        };
        use sha2::{Digest, Sha256};
        let hash = hex::encode(Sha256::digest(&body));
        if h.get(SHA256_HEADER).and_then(|v| v.to_str().ok()) != Some(hash.as_str()) {
            return reply(
                400,
                serde_json::json!({ "ok": false, "error": "hash mismatch", "error_code": "hash_mismatch" }),
            );
        }
        let mtime = h
            .get(SOURCE_MTIME)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        fs.store(&session, body.to_vec(), Some(hash.clone()), mtime);
        fs.sessions.get_mut(&sid).unwrap().complete = true;
        let hash = fs.stored_hash.clone().unwrap_or(hash);
        reply(
            201,
            serde_json::json!({ "ok": true, "file": { "size_bytes": body.len(), "content_hash": hash } }),
        )
    }

    async fn put_part(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath((sid, n)): AxPath<(String, u64)>,
        body: AxBytes,
    ) -> Response {
        let stall = {
            let mut fs = s.lock().unwrap();
            if let Some(r) = fs.gate(format!("PUT /api/upload/{sid}/part/{n}"), &h) {
                return r;
            }
            fs.stall == Some("part")
        };
        if stall {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        let mut fs = s.lock().unwrap();
        let part_size = fs.part_size;
        let Some(session) = fs.sessions.get_mut(&sid) else {
            return refused(404, "Upload session not found");
        };
        if n > 1 && !session.parts.contains_key(&1) {
            return refused(400, "Part 1 must be uploaded first");
        }
        if body.len() as u64 > part_size {
            return refused(413, "Part exceeds the 10 MB part size");
        }
        session.parts.insert(n, body.to_vec());
        reply(200, serde_json::json!({ "ok": true, "part_number": n }))
    }

    async fn complete(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(sid): AxPath<String>,
    ) -> Response {
        let stall = {
            let mut fs = s.lock().unwrap();
            if let Some(r) = fs.gate(format!("POST /api/upload/{sid}/complete"), &h) {
                return r;
            }
            fs.stall == Some("complete")
        };
        if stall {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        let mut fs = s.lock().unwrap();
        if fs.throttle_complete > 0 {
            fs.throttle_complete -= 1;
            return (
                AxStatus::TOO_MANY_REQUESTS,
                [("retry-after", "0")],
                Json(serde_json::json!({"ok": false, "error": "Too many requests"})),
            )
                .into_response();
        }
        if let Some((status, false)) = fs.complete_answer {
            return refused(status, "Not completed");
        }
        let Some(session) = fs.sessions.get(&sid).cloned() else {
            return refused(404, "Upload session not found");
        };
        let data: Vec<u8> = session.parts.values().flatten().copied().collect();
        if data.len() as u64 != session.size || !session.multipart {
            return refused(
                400,
                "Only some parts uploaded. Upload remaining parts before completing.",
            );
        }
        let mtime = h
            .get(SOURCE_MTIME)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        fs.store(&session, data, None, mtime);
        fs.sessions.get_mut(&sid).unwrap().complete = true;
        if let Some((status, true)) = fs.complete_answer {
            return refused(status, "Gateway time-out");
        }
        reply(
            201,
            serde_json::json!({ "ok": true, "file": { "size_bytes": session.size, "content_hash": null } }),
        )
    }

    async fn abort(State(s): State<Shared>, h: HeaderMap, AxPath(sid): AxPath<String>) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("DELETE /api/upload/{sid}"), &h) {
            return r;
        }
        fs.sessions.remove(&sid);
        reply(200, serde_json::json!({ "ok": true }))
    }

    async fn status(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(sid): AxPath<String>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("GET /api/upload/{sid}/status"), &h) {
            return r;
        }
        let complete = fs.sessions.get(&sid).is_some_and(|s| s.complete);
        reply(
            200,
            serde_json::json!({ "ok": true, "status": if complete { "complete" } else { "uploading" },
            "file_id": complete.then_some("file_x") }),
        )
    }

    async fn download(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
        uri: Uri,
    ) -> Response {
        let q = query(&uri);
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(line("GET", &format!("/api/files/{id}/download"), &q), &h) {
            return r;
        }
        if fs.live_file(&id).is_none() {
            return refused(404, "File not found");
        }
        let version = q
            .get("version")
            .map(|v| format!("&version={v}"))
            .unwrap_or_default();
        let target = format!("{}/r2/{id}?X-Amz-Signature=abc{version}", fs.storage_base);
        (AxStatus::FOUND, [("location", target)]).into_response()
    }

    async fn storage(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
        uri: Uri,
    ) -> Response {
        let q = query(&uri);
        let mut fs = s.lock().unwrap();
        fs.storage_hits += 1;
        if h.contains_key("authorization") {
            // R2 refuses a request that carries both a signature and a key.
            // Answered here, so that a test fails on the key it sent.
            fs.storage_saw_auth = true;
        }
        if h.contains_key(WORKSPACE_HINT) {
            fs.storage_saw_hint = true;
        }
        let range = h
            .get("range")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        fs.ranges.push(range.clone());
        let Some(i) = fs.live_file(&id) else {
            return (AxStatus::NOT_FOUND, "no such key").into_response();
        };
        let file = &fs.files[i];
        let tag = format!(
            "\"{id}-{}\"",
            q.get("version").unwrap_or(&file.version.to_string())
        );
        let mut data = match q.get("version").and_then(|v| v.parse::<u64>().ok()) {
            Some(v) if v != file.version => match file.versions.iter().find(|(n, _)| *n == v) {
                Some((_, d)) => d.clone(),
                None => return (AxStatus::NOT_FOUND, "no such version").into_response(),
            },
            _ => file.data.clone(),
        };
        if let Some(cut) = fs.storage_cut {
            data.truncate(cut);
        }
        if let Some((start, end)) = range.as_deref().and_then(|r| {
            let (start, end) = r.strip_prefix("bytes=")?.split_once('-')?;
            let last = data.len().checked_sub(1)?;
            let end = end.parse::<usize>().map_or(last, |end| end.min(last));
            Some((start.parse::<usize>().ok()?, end))
        }) {
            let len = data.len();
            return (
                AxStatus::PARTIAL_CONTENT,
                [
                    ("content-range", format!("bytes {start}-{end}/{len}")),
                    ("etag", tag),
                ],
                data[start..=end].to_vec(),
            )
                .into_response();
        }
        if fs.storage_chunked {
            let sent = futures_util::stream::iter([Ok::<_, std::io::Error>(data)]);
            let body = axum::body::Body::from_stream(sent);
            return (AxStatus::OK, [("etag", tag)], body).into_response();
        }
        (AxStatus::OK, [("etag", tag)], data).into_response()
    }

    async fn delete_file(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
        uri: Uri,
    ) -> Response {
        let q = query(&uri);
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(line("DELETE", &format!("/api/files/{id}"), &q), &h) {
            return r;
        }
        let Some(i) = fs.live_file(&id) else {
            return refused(404, "File not found");
        };
        let permanent = q.get("permanent").is_some_and(|v| v == "1");
        let trash_only = q.get("trash_only").is_some_and(|v| v == "1");
        let purge = permanent || (!trash_only && fs.files[i].deleted);
        if purge {
            fs.files.remove(i);
        } else {
            fs.files[i].deleted = true;
        }
        reply(200, serde_json::json!({ "ok": true, "permanent": purge }))
    }

    async fn delete_folder(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
        uri: Uri,
    ) -> Response {
        let q = query(&uri);
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(line("DELETE", &format!("/api/folders/{id}"), &q), &h) {
            return r;
        }
        let Some(i) = fs.folders.iter().position(|f| f.id == id) else {
            return refused(404, "Folder not found");
        };
        let permanent = q.get("permanent").is_some_and(|v| v == "1");
        let trash_only = q.get("trash_only").is_some_and(|v| v == "1");
        let purge = permanent || (!trash_only && fs.folders[i].deleted);
        if purge && fs.purge_passes > 0 {
            fs.purge_passes -= 1;
            return reply(
                202,
                serde_json::json!({ "ok": true, "permanent": true, "complete": false, "remaining": 10 }),
            );
        }
        if permanent && fs.purges_that_only_trash > 0 {
            fs.purges_that_only_trash -= 1;
            fs.folders[i].deleted = true;
            return reply(
                200,
                serde_json::json!({ "ok": true, "permanent": false, "complete": true }),
            );
        }
        if purge {
            fs.folders.remove(i);
            fs.files
                .retain(|f| f.folder.as_deref() != Some(id.as_str()));
        } else {
            fs.folders[i].deleted = true;
        }
        reply(
            200,
            serde_json::json!({ "ok": true, "permanent": purge, "complete": true }),
        )
    }

    async fn file_action(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath((id, action)): AxPath<(String, String)>,
        Json(b): Json<serde_json::Value>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("PUT /api/files/{id}/{action}"), &h) {
            return r;
        }
        let Some(i) = fs.live_file(&id) else {
            return refused(404, "File not found");
        };
        let folder = match action.as_str() {
            "move" => b["folder_id"].as_str().map(str::to_string),
            _ => fs.files[i].folder.clone(),
        };
        let ignore = action == "move" && fs.move_ignores_name;
        let name = match b["name"].as_str() {
            Some(n) if !ignore => n.to_string(),
            _ => fs.files[i].name.clone(),
        };
        if fs
            .files
            .iter()
            .any(|f| !f.deleted && f.id != id && f.name == name && f.folder == folder)
        {
            return refused(
                409,
                "A file with this name already exists in the target folder",
            );
        }
        fs.files[i].folder = folder;
        fs.files[i].name = name.clone();
        if action == "move" && fs.move_reply_without_name {
            return reply(200, serde_json::json!({ "ok": true }));
        }
        reply(200, serde_json::json!({ "ok": true, "name": name }))
    }

    async fn folder_action(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath((id, action)): AxPath<(String, String)>,
        Json(b): Json<serde_json::Value>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("PUT /api/folders/{id}/{action}"), &h) {
            return r;
        }
        let Some(i) = fs.folders.iter().position(|f| f.id == id && !f.deleted) else {
            return refused(404, "Folder not found");
        };
        let parent = match action.as_str() {
            "move" => b["parent_id"].as_str().map(str::to_string),
            _ => fs.folders[i].parent.clone(),
        };
        let ignore = action == "move" && fs.move_ignores_name;
        let name = match b["name"].as_str() {
            Some(n) if !ignore => n.to_string(),
            _ => fs.folders[i].name.clone(),
        };
        if fs
            .folders
            .iter()
            .any(|f| !f.deleted && f.id != id && f.name == name && f.parent == parent)
        {
            return refused(409, "A folder with this name already exists");
        }
        fs.folders[i].parent = parent;
        fs.folders[i].name = name.clone();
        if action == "move" && fs.move_reply_without_name {
            return reply(200, serde_json::json!({ "ok": true }));
        }
        reply(200, serde_json::json!({ "ok": true, "name": name }))
    }

    async fn file_share(
        s: State<Shared>,
        h: HeaderMap,
        AxPath((id, action)): AxPath<(String, String)>,
        body: AxBytes,
    ) -> Response {
        if action != "share" {
            return refused(404, "Not found");
        }
        share(s, h, AxPath(("files".to_string(), id)), body).await
    }

    async fn folder_share(
        s: State<Shared>,
        h: HeaderMap,
        AxPath((id, action)): AxPath<(String, String)>,
        body: AxBytes,
    ) -> Response {
        if action != "share" {
            return refused(404, "Not found");
        }
        share(s, h, AxPath(("folders".to_string(), id)), body).await
    }

    async fn copy(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
        Json(b): Json<serde_json::Value>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("POST /api/files/{id}/copy"), &h) {
            return r;
        }
        let Some(i) = fs.live_file(&id) else {
            return refused(404, "File not found");
        };
        let mut copy = fs.files[i].clone();
        copy.id = fs.id("file");
        copy.folder = b["folder_id"].as_str().map(str::to_string);
        copy.name = if fs.copy_ignores_name {
            format!("Copy of {}", copy.name)
        } else {
            b["name"].as_str().unwrap().to_string()
        };
        let (cid, cname) = (copy.id.clone(), copy.name.clone());
        fs.files.push(copy);
        if fs.copy_ignores_name {
            return reply(201, serde_json::json!({ "ok": true, "file_id": cid }));
        }
        reply(
            201,
            serde_json::json!({ "ok": true, "file_id": cid, "name": cname }),
        )
    }

    async fn item_state(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath((route, id)): AxPath<(String, String)>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("GET /api/{route}/{id}"), &h) {
            return r;
        }
        let deleted = if route == "files" {
            fs.files.iter().find(|f| f.id == id).map(|f| f.deleted)
        } else {
            fs.folders.iter().find(|f| f.id == id).map(|f| f.deleted)
        };
        let Some(deleted) = deleted else {
            return refused(404, "Not found");
        };
        let deleted_at = deleted.then_some(1_700_000_200);
        let key = if route == "files" { "file" } else { "folder" };
        let row = fs.folders.iter().find(|f| f.id == id);
        let (name, parent) = row.map(|f| (&f.name, &f.parent)).unzip();
        if fs.bare_item_state {
            return reply(200, serde_json::json!({ "ok": true, key: { "id": id } }));
        }
        // As Dosya answers: a trashed folder is found, a trashed file is not.
        if deleted && route == "files" {
            return refused(404, "File not found");
        }
        reply(
            200,
            serde_json::json!({ "ok": true, key: { "id": id, "deleted_at": deleted_at,
            "is_deleted": u8::from(deleted), "name": name, "parent_id": parent } }),
        )
    }

    async fn restore(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath((route, id)): AxPath<(String, String)>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("PUT /api/{route}/{id}"), &h) {
            return r;
        }
        if route == "files" {
            let Some(i) = fs.live_file(&id) else {
                return refused(404, "File not found");
            };
            let parent = fs.files[i].folder.clone();
            if fs
                .folders
                .iter()
                .any(|f| Some(&f.id) == parent.as_ref() && f.deleted)
            {
                return refused(409, "Restore the folder first");
            }
            let name = fs.files[i].name.clone();
            if fs
                .files
                .iter()
                .any(|f| !f.deleted && f.folder == parent && f.name == name)
            {
                return refused(
                    409,
                    &format!("A file named \"{name}\" already exists in this folder - rename or move it first"),
                );
            }
            fs.files[i].deleted = false;
        } else if let Some(i) = fs.folders.iter().position(|f| f.id == id) {
            // As Dosya: with no live folder to go back to, the root.
            let parent = fs.folders[i].parent.clone();
            let home = parent.filter(|p| fs.folders.iter().any(|f| f.id == *p && !f.deleted));
            fs.folders[i].parent = home;
            fs.folders[i].deleted = false;
        }
        reply(200, serde_json::json!({ "ok": true }))
    }

    async fn versions(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("GET /api/files/{id}/versions"), &h) {
            return r;
        }
        let Some(i) = fs.live_file(&id) else {
            return refused(404, "File not found");
        };
        let f = &fs.files[i];
        let mut rows = vec![
            serde_json::json!({ "version_number": f.version, "size_bytes": f.data.len(),
            "created_at": 1_700_000_000 + f.version * 10 }),
        ];
        for (n, d) in &f.versions {
            rows.push(serde_json::json!({ "version_number": n, "size_bytes": d.len(), "created_at": 1_700_000_000 + n * 10 }));
        }
        reply(
            200,
            serde_json::json!({ "ok": true, "current_version": f.version, "versions": rows }),
        )
    }

    async fn restore_version(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(id): AxPath<String>,
        Json(b): Json<serde_json::Value>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("POST /api/files/{id}/versions/restore"), &h) {
            return r;
        }
        let n = b["version_number"].as_u64().unwrap();
        let Some(i) = fs.live_file(&id) else {
            return refused(404, "File not found");
        };
        let Some(data) = fs.files[i]
            .versions
            .iter()
            .find(|(v, _)| *v == n)
            .map(|(_, d)| d.clone())
        else {
            return refused(404, "Version not found");
        };
        let f = &mut fs.files[i];
        let old = std::mem::replace(&mut f.data, data);
        f.versions.push((f.version, old));
        f.version += 1;
        let made = f.version;
        reply(
            200,
            serde_json::json!({ "ok": true, "version": made, "restored_from": n }),
        )
    }

    async fn share(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath((route, id)): AxPath<(String, String)>,
        body: AxBytes,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        let method = if body.is_empty() { "GET" } else { "POST" };
        if let Some(r) = fs.gate(format!("{method} /api/{route}/{id}/share"), &h) {
            return r;
        }
        if method == "GET" {
            let links: Vec<_> = fs
                .links
                .iter()
                .filter(|(_, item, revoked)| item == &id && !revoked)
                .map(|(l, _, _)| serde_json::json!({ "id": l, "url": format!("https://dosya.dev/s/{l}") }))
                .collect();
            return reply(200, serde_json::json!({ "ok": true, "links": links }));
        }
        let b: serde_json::Value = serde_json::from_slice(&body).unwrap();
        fs.share_requests.push(b.clone());
        if let Some((status, body)) = fs.share_refusal.clone() {
            return (AxStatus::from_u16(status).unwrap(), body).into_response();
        }
        let link = fs.id("sl");
        fs.links.push((link.clone(), id, false));
        let expires_at = fs
            .share_expiry
            .clone()
            .unwrap_or_else(|| b["expires_at"].clone());
        let mut made = serde_json::json!({ "id": link,
            "url": format!("https://dosya.dev/s/{link}"), "expires_at": expires_at });
        let protected = fs
            .share_protected
            .clone()
            .unwrap_or_else(|| b["password"].is_string().into());
        if !protected.is_null() {
            made["is_password_protected"] = protected;
        }
        reply(201, serde_json::json!({ "ok": true, "link": made }))
    }

    async fn revoke(
        State(s): State<Shared>,
        h: HeaderMap,
        AxPath(link): AxPath<String>,
    ) -> Response {
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(format!("POST /api/shares/{link}/revoke"), &h) {
            return r;
        }
        match fs.links.iter_mut().find(|(l, _, _)| *l == link) {
            Some(l) if l.2 => refused(409, "Already revoked"),
            Some(l) => {
                l.2 = true;
                reply(200, serde_json::json!({ "ok": true }))
            }
            None => refused(404, "Not found"),
        }
    }

    async fn search(State(s): State<Shared>, h: HeaderMap, uri: Uri) -> Response {
        let q = query(&uri);
        let mut fs = s.lock().unwrap();
        if let Some(r) = fs.gate(line("GET", "/api/search", &q), &h) {
            return r;
        }
        let term = q.get("q").cloned().unwrap_or_default().to_lowercase();
        let mut files: Vec<_> = fs
            .files
            .iter()
            .filter(|f| !f.deleted && f.name.to_lowercase().contains(&term))
            .map(Fs::file_json)
            .collect();
        let mut folders: Vec<_> = fs
            .folders
            .iter()
            .filter(|f| !f.deleted && f.name.to_lowercase().contains(&term))
            .map(|f| fs.folder_json(f))
            .collect();
        if fs.rows_without_parent {
            files
                .iter_mut()
                .chain(folders.iter_mut())
                .for_each(without_parent);
        }
        let body = serde_json::json!({ "ok": true, "files": files, "folders": folders,
            "pagination": { "has_more": fs.search_never_ends } });
        reply(200, fs.without_array(body))
    }

    /// The double with one workspace and the API's own thresholds scaled
    /// down: parts of 400 bytes above 1000 bytes.
    async fn double() -> (Shared, DosyaProvider) {
        double_with(vec![("ws_1".into(), "Main".into())], None).await
    }

    async fn double_with(
        ws_list: Vec<(String, String)>,
        workspace_id: Option<&str>,
    ) -> (Shared, DosyaProvider) {
        let state: Shared = Arc::new(Mutex::new(Fs {
            workspaces: ws_list,
            per_page: 500,
            single_max: 1000,
            part_size: 400,
            ..Default::default()
        }));
        let storage_app = axum::Router::new()
            .route("/r2/{id}", get(storage))
            .with_state(state.clone());
        let storage_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.lock().unwrap().storage_base =
            format!("http://{}", storage_listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(storage_listener, storage_app).await.ok();
        });
        let api = axum::Router::new()
            .route("/api/workspaces", get(workspaces))
            .route("/api/workspaces/{id}", get(workspace))
            .route("/api/folders/tree", get(tree))
            .route("/api/files", get(list))
            .route("/api/folders", post(create_folder))
            .route("/api/upload/init", post(init))
            .route("/api/upload/{sid}", put(put_single).delete(abort))
            .route("/api/upload/{sid}/part/{n}", put(put_part))
            .route("/api/upload/{sid}/complete", post(complete))
            .route("/api/upload/{sid}/status", get(status))
            .route("/api/files/{id}/download", get(download))
            // The router matches a literal segment before a parameter, so
            // each resource names every method it answers on one route.
            .route(
                "/api/files/{id}",
                get(
                    |s: State<Shared>, h: HeaderMap, AxPath(id): AxPath<String>| {
                        item_state(s, h, AxPath(("files".to_string(), id)))
                    },
                )
                .delete(delete_file)
                .put(
                    |s: State<Shared>, h: HeaderMap, AxPath(id): AxPath<String>| {
                        restore(s, h, AxPath(("files".to_string(), id)))
                    },
                ),
            )
            .route(
                "/api/folders/{id}",
                get(
                    |s: State<Shared>, h: HeaderMap, AxPath(id): AxPath<String>| {
                        item_state(s, h, AxPath(("folders".to_string(), id)))
                    },
                )
                .delete(delete_folder)
                .put(
                    |s: State<Shared>, h: HeaderMap, AxPath(id): AxPath<String>| {
                        restore(s, h, AxPath(("folders".to_string(), id)))
                    },
                ),
            )
            .route("/api/files/{id}/copy", post(copy))
            .route("/api/files/{id}/versions", get(versions))
            .route("/api/files/{id}/versions/restore", post(restore_version))
            .route(
                "/api/files/{id}/{action}",
                put(file_action).get(file_share).post(file_share),
            )
            .route(
                "/api/folders/{id}/{action}",
                put(folder_action).get(folder_share).post(folder_share),
            )
            .route("/api/shares/{link}/revoke", post(revoke))
            .route("/api/search", get(search))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, api).await.ok();
        });
        let mut provider = DosyaProvider::new(DosyaConfig {
            api_key: SecretString::from("dos_test".to_string()),
            workspace_id: workspace_id.map(str::to_string),
            initial_path: None,
        });
        provider.api_base = format!("http://{addr}/api");
        provider.retry.base_delay_ms = 10;
        provider.retry.max_delay_ms = 50;
        provider.slot_wait = Duration::from_millis(20);
        provider.slot_max_wait = Duration::from_secs(5);
        provider.loopback_grants = true;
        (state, provider)
    }

    async fn connected() -> (Shared, DosyaProvider) {
        let (state, mut provider) = double().await;
        provider.connect().await.unwrap();
        (state, provider)
    }

    fn add_folder(state: &Shared, name: &str, parent: Option<&str>) -> String {
        let mut fs = state.lock().unwrap();
        let id = fs.id("fld");
        fs.folders.push(Folder {
            id: id.clone(),
            name: name.into(),
            parent: parent.map(str::to_string),
            deleted: false,
        });
        id
    }

    fn add_file(state: &Shared, name: &str, folder: Option<&str>, data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let mut fs = state.lock().unwrap();
        let id = fs.id("file");
        fs.files.push(File {
            id: id.clone(),
            name: name.into(),
            folder: folder.map(str::to_string),
            data: data.to_vec(),
            hash: Some(hex::encode(Sha256::digest(data))),
            deleted: false,
            version: 1,
            versions: Vec::new(),
            mtime: None,
        });
        id
    }

    fn log_of(state: &Shared) -> Vec<String> {
        state.lock().unwrap().log.clone()
    }

    /// Whether a `DELETE` that can purge was sent: any but a trash.
    fn purge_sent(log: &[String]) -> bool {
        log.iter()
            .any(|l| l.starts_with("DELETE ") && !l.contains("trash_only=1"))
    }

    fn temp_with(data: &[u8]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), data).unwrap();
        file
    }

    // ─── Config and connect ───

    #[test]
    fn config_takes_the_key_from_the_password_and_the_workspace_from_the_options() {
        let mut extra = HashMap::new();
        extra.insert("workspace_id".to_string(), " ws_9 ".to_string());
        let config = ProviderConfig {
            name: "d".into(),
            provider_type: ProviderType::Dosya,
            host: String::new(),
            port: None,
            username: Some("ignored@example.com".into()),
            password: Some(" dos_abc \n".into()),
            initial_path: Some(" spaced ".into()),
            extra,
        };
        let c = DosyaConfig::from_provider_config(&config).unwrap();
        assert_eq!(c.api_key.expose_secret(), "dos_abc");
        assert_eq!(c.workspace_id.as_deref(), Some("ws_9"));
        assert_eq!(c.initial_path.as_deref(), Some(" spaced "));
        assert!(!format!("{c:?}").contains("dos_abc"));
        let missing = ProviderConfig {
            password: None,
            ..config
        };
        assert!(matches!(
            DosyaConfig::from_provider_config(&missing),
            Err(ProviderError::InvalidConfig(_))
        ));
    }

    #[tokio::test]
    async fn connect_adopts_the_only_workspace_the_key_reaches() {
        let (_state, mut provider) = double().await;
        provider.connect().await.unwrap();
        assert_eq!(provider.workspace_id(), "ws_1");
        assert_eq!(provider.display_name(), "Dosya (Main)");
        assert_eq!(provider.account_email().as_deref(), Some("me@example.com"));
    }

    #[tokio::test]
    async fn connect_with_several_workspaces_and_none_chosen_lists_them() {
        let (_state, mut provider) = double_with(
            vec![
                ("ws_1".into(), "Main".into()),
                ("ws_2".into(), "Work".into()),
            ],
            None,
        )
        .await;
        match provider.connect().await {
            Err(ProviderError::InvalidConfig(m)) => {
                assert!(
                    m.contains("ws_1 (Main)") && m.contains("ws_2 (Work)"),
                    "{m}"
                );
            }
            other => panic!("expected the choices, got {other:?}"),
        }
        assert!(!provider.is_connected());
    }

    #[tokio::test]
    async fn connect_uses_the_chosen_workspace_and_refuses_one_the_key_does_not_reach() {
        let two = vec![
            ("ws_1".into(), "Main".into()),
            ("ws_2".into(), "Work".into()),
        ];
        let (_state, mut provider) = double_with(two.clone(), Some("ws_2")).await;
        provider.connect().await.unwrap();
        assert_eq!(provider.workspace_id(), "ws_2");
        let (_state, mut provider) = double_with(two, Some("ws_3")).await;
        assert!(matches!(
            provider.connect().await,
            Err(ProviderError::InvalidConfig(_))
        ));
    }

    #[tokio::test]
    async fn a_connect_whose_first_folder_is_missing_leaves_no_session() {
        let (state, mut provider) = double().await;
        add_folder(&state, "docs", None);
        provider.config.initial_path = Some("/gone".into());
        let refused = provider.connect().await;
        crate::providers::assert_start_folder_refused(&refused, &provider, "/gone");
        assert_eq!(provider.account_email(), None);
        provider.config.initial_path = Some("/docs".into());
        provider.connect().await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/docs");
        // A reconnect that is refused does not keep the session before it.
        assert!(provider.sync_namespace_identity().is_some());
        provider.config.workspace_id = Some("ws_none".into());
        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert_eq!(provider.sync_namespace_identity(), None);
        assert_eq!(provider.account_email(), None);
    }

    #[tokio::test]
    async fn connect_with_a_key_that_reaches_no_workspace_is_refused() {
        let (_state, mut provider) = double_with(Vec::new(), None).await;
        assert!(matches!(
            provider.connect().await,
            Err(ProviderError::PermissionDenied(_))
        ));
    }

    #[tokio::test]
    async fn a_wrong_key_is_an_authentication_failure_and_is_sent_once() {
        let (state, mut provider) = double().await;
        provider.config.api_key = SecretString::from("dos_wrong".to_string());
        assert!(matches!(
            provider.connect().await,
            Err(ProviderError::AuthenticationFailed(_))
        ));
        assert_eq!(
            state.lock().unwrap().unauthenticated,
            1,
            "a 401 is not retried"
        );
    }

    // ─── Listing ───

    #[tokio::test]
    async fn a_paged_listing_reads_every_page_and_keeps_each_folder_once() {
        let (state, mut provider) = connected().await;
        state.lock().unwrap().per_page = 2;
        add_folder(&state, "a", None);
        add_folder(&state, "b", None);
        for i in 0..5 {
            add_file(&state, &format!("f{i}.txt"), None, b"x");
        }
        let entries = provider.list("/").await.unwrap();
        let dirs: Vec<_> = entries
            .iter()
            .filter(|e| e.is_dir)
            .map(|e| e.name.as_str())
            .collect();
        let files: Vec<_> = entries
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            dirs,
            ["a", "b"],
            "a folder repeated on every page is listed once"
        );
        assert_eq!(files.len(), 5, "every page of files is read: {files:?}");
        let pages = log_of(&state)
            .iter()
            .filter(|l| l.starts_with("GET /api/files?"))
            .count();
        assert_eq!(pages, 3);
    }

    #[tokio::test]
    async fn a_nested_path_resolves_through_the_folder_tree_and_lists_its_files() {
        let (state, mut provider) = connected().await;
        let docs = add_folder(&state, "docs", None);
        let sub = add_folder(&state, "sub", Some(&docs));
        add_file(&state, "deep.txt", Some(&sub), b"deep");
        let entries = provider.list("/docs/sub").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "/docs/sub/deep.txt");
        assert_eq!(entries[0].size, 4);
        assert!(entries[0].metadata.contains_key("sha256"));
        let log = log_of(&state);
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("GET /api/folders/tree"))
                .count(),
            1
        );
        assert!(log.iter().any(|l| l.contains(&format!("folder_id={sub}"))));
        assert!(matches!(
            provider.list("/nope").await,
            Err(ProviderError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn root_requests_carry_no_folder_id() {
        let (state, mut provider) = connected().await;
        provider.list("/").await.unwrap();
        let log = log_of(&state);
        let root = log
            .iter()
            .find(|l| l.starts_with("GET /api/files?"))
            .unwrap();
        assert!(!root.contains("folder_id"), "{root}");
    }

    // ─── Upload ───

    #[tokio::test]
    async fn a_small_file_goes_in_one_put_with_its_hash_and_mtime() {
        let (state, mut provider) = connected().await;
        // Above one body window (256 KiB), so the bar has a step to show,
        // and below the single-request ceiling this double answers.
        const LEN: usize = 300 * 1024;
        state.lock().unwrap().single_max = LEN as u64;
        let local = temp_with(&vec![7u8; LEN]);
        let (cb, updates) = crate::providers::upload_progress::fixture::recorder();
        provider
            .upload(local.path().to_str().unwrap(), "/small.bin", Some(cb))
            .await
            .unwrap();
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert_eq!(fs.files[0].data.len(), LEN);
        assert!(fs.files[0].hash.is_some());
        assert!(
            fs.mtimes[0]
                .as_deref()
                .is_some_and(|m| m.parse::<u64>().is_ok()),
            "mtime header sent"
        );
        assert!(!fs.log.iter().any(|l| l.contains("/part/")));
        assert!(!fs.log.iter().any(|l| l.starts_with("DELETE /api/upload/")));
        crate::providers::upload_progress::fixture::assert_real_progress(
            &updates.lock().unwrap(),
            LEN as u64,
            true,
        );
    }

    #[tokio::test]
    async fn a_large_file_goes_in_parts_with_part_one_alone_first() {
        let (state, mut provider) = connected().await;
        let data: Vec<u8> = (0..2_300u32).map(|i| (i % 251) as u8).collect();
        let local = temp_with(&data);
        let (cb, updates) = crate::providers::upload_progress::fixture::recorder();
        provider
            .upload(local.path().to_str().unwrap(), "/large.bin", Some(cb))
            .await
            .unwrap();
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert_eq!(fs.files[0].data, data, "the parts join to the file");
        let parts: Vec<_> = fs
            .log
            .iter()
            .filter(|l| l.contains("/part/"))
            .cloned()
            .collect();
        assert_eq!(parts.len(), 6);
        assert!(
            parts[0].ends_with("/part/1"),
            "part 1 goes first: {parts:?}"
        );
        let complete = fs
            .log
            .iter()
            .position(|l| l.ends_with("/complete"))
            .unwrap();
        let last_part = fs.log.iter().rposition(|l| l.contains("/part/")).unwrap();
        assert!(complete > last_part, "complete after every part");
        assert!(fs.mtimes[0].is_some(), "the mtime rides on complete");
        crate::providers::upload_progress::fixture::assert_real_progress(
            &updates.lock().unwrap(),
            2_300,
            true,
        );
    }

    #[tokio::test]
    async fn an_empty_file_is_refused_before_any_request() {
        let (state, mut provider) = connected().await;
        let local = temp_with(b"");
        let before = log_of(&state).len();
        match provider
            .upload(local.path().to_str().unwrap(), "/empty.txt", None)
            .await
        {
            Err(ProviderError::NotSupported(m)) => assert!(m.contains("empty"), "{m}"),
            other => panic!("expected NotSupported, got {other:?}"),
        }
        assert_eq!(log_of(&state).len(), before, "nothing was sent");
    }

    #[tokio::test]
    async fn a_busy_upload_slot_is_waited_for() {
        let (state, mut provider) = connected().await;
        state.lock().unwrap().busy_inits = 2;
        let local = temp_with(b"hello");
        provider
            .upload(local.path().to_str().unwrap(), "/hello.txt", None)
            .await
            .unwrap();
        let inits = log_of(&state)
            .iter()
            .filter(|l| *l == "POST /api/upload/init")
            .count();
        assert_eq!(inits, 3);
        assert_eq!(state.lock().unwrap().files.len(), 1);
    }

    /// The folder moved while the upload waited for a slot, with a new one
    /// made in its place: the file goes to the folder at the path now.
    #[tokio::test]
    async fn an_upload_that_waited_for_a_slot_goes_to_the_folder_there_now() {
        let (state, mut provider) = connected().await;
        let old = add_folder(&state, "docs", None);
        {
            let mut fs = state.lock().unwrap();
            fs.busy_inits = 1;
            let moved = old.clone();
            fs.on_request = Some(Arc::new(move |line, fs| {
                if line == "POST /api/upload/init" && fs.busy_inits == 1 {
                    let docs = fs.folders.iter_mut().find(|f| f.id == moved).unwrap();
                    docs.name = "docs-2025".into();
                    fs.folders.push(Folder {
                        id: "fld_new".into(),
                        name: "docs".into(),
                        parent: None,
                        deleted: false,
                    });
                }
            }));
        }
        let local = temp_with(b"hello");
        provider
            .upload(local.path().to_str().unwrap(), "/docs/hello.txt", None)
            .await
            .unwrap();
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert_eq!(fs.files[0].folder.as_deref(), Some("fld_new"));
    }

    #[tokio::test]
    async fn a_slot_that_never_frees_ends_in_an_error_within_the_bound() {
        let (state, mut provider) = connected().await;
        state.lock().unwrap().busy_inits = u32::MAX;
        provider.slot_max_wait = Duration::from_millis(100);
        let local = temp_with(b"hello");
        let err = provider
            .upload(local.path().to_str().unwrap(), "/hello.txt", None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::ServerError(ref m) if m.contains("uploads in flight")),
            "{err:?}"
        );
        let inits = log_of(&state)
            .iter()
            .filter(|l| *l == "POST /api/upload/init")
            .count();
        assert!((2..=7).contains(&inits), "waited and bounded: {inits}");
    }

    /// The Dosya row of the transfer table in `docs/CLI-GUIDE.md` says what
    /// `agent-info` does for the native API.
    #[test]
    fn the_cli_guide_row_says_what_the_capabilities_say() {
        use crate::transfer_dag::Capability;
        let guide = include_str!("../../../docs/CLI-GUIDE.md");
        let table = guide
            .split("| Protocol(s) | Parallel files |")
            .nth(1)
            .expect("the transfer table");
        let row: Vec<&str> = table
            .lines()
            .find(|line| line.starts_with("| Dosya |"))
            .expect("the Dosya row")
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        assert_eq!(row.len(), 8, "{row:?}");
        let caps = crate::agent_session::transfer_capabilities_for_provider_type(
            ProviderType::Dosya,
            "dosya",
        );
        let yes = |capability: Capability| {
            if capability == Capability::Supported {
                "yes"
            } else {
                "no"
            }
        };
        let slots = caps.max_file_slots.unwrap();
        assert_eq!(
            row[1],
            format!("{} ({slots} slots)", yes(caps.file_parallel))
        );
        assert_eq!(row[2], yes(caps.session_pool));
        assert_eq!(row[3], yes(caps.strict_concurrent_range_download));
        assert_eq!(row[4].split(' ').next(), Some(yes(caps.multipart_upload)));
        assert_eq!(
            row[5],
            format!(
                "{} / {}",
                yes(caps.resume_download),
                yes(caps.resume_upload)
            )
        );
        assert_eq!(row[6].split(' ').next(), Some(yes(caps.server_checksum)));
        assert_eq!(row[7], yes(caps.rate_limited_api));
    }

    /// The release of a session is one attempt: refused, it is not sent again
    /// and the upload still fails for its own reason.
    #[tokio::test]
    async fn a_refused_session_release_does_not_change_the_error_of_the_upload() {
        let (state, mut provider) = connected().await;
        {
            let mut fs = state.lock().unwrap();
            // A layout the provider refuses: more parts than the file holds.
            fs.part_size = 100_000_000;
            fs.on_request = Some(Arc::new(|line, fs| {
                if line.starts_with("DELETE /api/upload/") {
                    fs.unavailable = 1;
                }
            }));
        }
        let local = temp_with(&[1u8; 1_500]);
        let error = provider
            .upload(local.path().to_str().unwrap(), "/f.bin", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("which was not used"), "{error}");
        assert_eq!(sent(&state, "DELETE /api/upload/"), 1);
    }

    #[tokio::test]
    async fn a_failed_upload_releases_its_session() {
        let (state, mut provider) = connected().await;
        // A layout the provider refuses: more parts than the file holds.
        state.lock().unwrap().part_size = 100_000_000;
        let data = vec![1u8; 2_000];
        let local = temp_with(&data);
        assert!(provider
            .upload(local.path().to_str().unwrap(), "/x.bin", None)
            .await
            .is_err());
        let log = log_of(&state);
        assert!(
            log.iter().any(|l| l.starts_with("DELETE /api/upload/upl_")),
            "{log:?}"
        );
        assert!(state.lock().unwrap().sessions.is_empty());
    }

    #[tokio::test]
    async fn an_upload_into_a_folder_sends_its_id() {
        let (state, mut provider) = connected().await;
        let docs = add_folder(&state, "docs", None);
        let local = temp_with(b"abc");
        provider
            .upload(local.path().to_str().unwrap(), "/docs/a.txt", None)
            .await
            .unwrap();
        assert_eq!(
            state.lock().unwrap().files[0].folder.as_deref(),
            Some(docs.as_str())
        );
    }

    // ─── Download ───

    #[tokio::test]
    async fn a_download_follows_the_grant_without_the_key() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"hello world");
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.txt");
        provider
            .download("/a.txt", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"hello world");
        let fs = state.lock().unwrap();
        assert_eq!(fs.storage_hits, 1);
        assert!(
            !fs.storage_saw_auth,
            "the API key reached the storage origin"
        );
        assert!(
            !fs.storage_saw_hint,
            "the workspace hint reached the storage origin"
        );
    }

    #[tokio::test]
    async fn the_client_follows_no_redirect_with_the_key() {
        let fx = crate::providers::redirect_policy::fixture::spawn("authorization").await;
        let provider = DosyaProvider::new(DosyaConfig {
            api_key: SecretString::from("dos_test".to_string()),
            workspace_id: None,
            initial_path: None,
        });
        let resp = provider
            .client
            .get(&fx.cross)
            .header(AUTHORIZATION, provider.bearer().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert!(!fx.other_origin_reached());
        assert!(!fx.secret_leaked());
    }

    #[tokio::test]
    async fn a_resumed_download_asks_the_storage_for_the_rest() {
        let (state, mut provider) = connected().await;
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        add_file(&state, "r.bin", None, &data);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("r.bin");
        provider
            .download("/r.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().ranges, vec![None]);
        std::fs::remove_file(&out).unwrap();

        // What a download cut after 400 bytes leaves: the part, and the
        // record of the version it came from.
        let id = state.lock().unwrap().files[0].id.clone();
        let url = provider.download_grant(&id, None, "/r.bin").await.unwrap();
        let answer = provider.client.get(url).send().await.unwrap();
        let version =
            crate::providers::multi_thread::RangeSourceFingerprint::of_answer(&answer).unwrap();
        drop(answer);
        let source = crate::providers::atomic_write::ResumeSource::new(
            "dosya",
            &provider.api_base,
            &provider.workspace_id,
            &id,
        );
        use tokio::io::AsyncWriteExt;
        let mut part =
            crate::providers::atomic_write::ResumableFile::open_fresh(out.to_str().unwrap())
                .await
                .unwrap()
                .bind_source(&source)
                .await
                .unwrap();
        part.record_source(&version).await;
        part.write_all(&data[..400]).await.unwrap();
        part.file_mut().flush().await.unwrap();
        drop(part);
        state.lock().unwrap().ranges.clear();

        provider
            .resume_download("/r.bin", out.to_str().unwrap(), 400, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), data);
        let fs = state.lock().unwrap();
        // The last byte held is asked again, to check it is the same file.
        assert_eq!(fs.ranges, vec![Some("bytes=399-".to_string())]);
        assert!(!fs.storage_saw_auth, "the API key reached the storage");
        assert!(!fs.storage_saw_hint, "the workspace reached the storage");
    }

    #[tokio::test]
    async fn a_file_read_into_memory_comes_whole_and_without_the_key() {
        let (state, mut provider) = connected().await;
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        add_file(&state, "r.bin", None, &data);
        assert_eq!(provider.download_to_bytes("/r.bin").await.unwrap(), data);
        assert!(!state.lock().unwrap().storage_saw_auth);
    }

    /// `hashsum` reads a file in windows and failed on every Dosya file.
    #[tokio::test]
    async fn a_window_of_a_file_is_read_from_the_storage_without_the_key() {
        let (state, mut provider) = connected().await;
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        add_file(&state, "r.bin", None, &data);
        assert_eq!(
            provider.read_range("/r.bin", 10, 20).await.unwrap(),
            &data[10..30]
        );
        assert_eq!(
            provider.read_range("/r.bin", 990, 10).await.unwrap(),
            &data[990..]
        );
        assert!(provider
            .read_range("/r.bin", 5, 0)
            .await
            .unwrap()
            .is_empty());
        assert!(provider.read_range("/none.bin", 0, 5).await.is_err());
        let fs = state.lock().unwrap();
        assert_eq!(
            fs.ranges,
            vec![
                Some("bytes=10-29".to_string()),
                Some("bytes=990-999".to_string())
            ]
        );
        assert!(!fs.storage_saw_auth);
    }

    // ─── Delete ───

    #[tokio::test]
    async fn a_delete_sends_trash_only_and_never_a_bare_delete() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        let dir = add_folder(&state, "d", None);
        provider.delete("/a.txt").await.unwrap();
        provider.rmdir("/d").await.unwrap();
        let log = log_of(&state);
        let deletes: Vec<_> = log
            .iter()
            .filter(|l| l.starts_with("DELETE /api/"))
            .collect();
        assert_eq!(
            deletes,
            [
                &format!("DELETE /api/files/{id}?trash_only=1"),
                &format!("DELETE /api/folders/{dir}?trash_only=1")
            ]
        );
        let fs = state.lock().unwrap();
        assert!(fs.files[0].deleted, "the file is in the trash, not purged");
    }

    #[tokio::test]
    async fn rmdir_refuses_a_folder_that_holds_anything() {
        let (state, mut provider) = connected().await;
        let dir = add_folder(&state, "d", None);
        add_file(&state, "in.txt", Some(&dir), b"x");
        assert!(matches!(
            provider.rmdir("/d").await,
            Err(ProviderError::DirectoryNotEmpty(_))
        ));
        assert!(!log_of(&state).iter().any(|l| l.starts_with("DELETE")));
    }

    #[tokio::test]
    async fn a_permanent_delete_sends_permanent_and_a_folder_purge_repeats_while_incomplete() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        let dir = add_folder(&state, "big", None);
        state.lock().unwrap().purge_passes = 3;
        assert!(provider.delete_permanent("/a.txt").await.unwrap());
        assert!(provider.delete_permanent("/big").await.unwrap());
        let log = log_of(&state);
        assert!(log.contains(&format!("DELETE /api/files/{id}?permanent=1")));
        let passes = log
            .iter()
            .filter(|l| **l == format!("DELETE /api/folders/{dir}?permanent=1"))
            .count();
        assert_eq!(passes, 4, "three 202 passes, then the complete one");
        let fs = state.lock().unwrap();
        assert!(fs.files.is_empty() && fs.folders.is_empty());
        assert!(!log
            .iter()
            .any(|l| l.starts_with("DELETE /api/files/") && !l.contains('?')));
    }

    #[tokio::test]
    async fn a_permanent_delete_after_a_delete_purges_the_trashed_item() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        provider.delete("/a.txt").await.unwrap();
        assert!(provider.delete_permanent("/a.txt").await.unwrap());
        assert!(state.lock().unwrap().files.is_empty());
        assert!(
            !provider.delete_permanent("/a.txt").await.unwrap(),
            "nothing left to purge"
        );
    }

    // ─── Trash ───

    #[tokio::test]
    async fn the_trash_lists_restores_and_purges_its_roots() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        add_file(&state, "b.txt", None, b"b");
        provider.delete("/a.txt").await.unwrap();
        provider.delete("/b.txt").await.unwrap();
        // A folder trashed with the one above it is not listed on its own.
        let outer = add_folder(&state, "outer", None);
        let inner = add_folder(&state, "inner", Some(&outer));
        {
            let mut fs = state.lock().unwrap();
            fs.folders.iter_mut().for_each(|f| f.deleted = true);
            fs.trashed_inside.push(inner);
        }
        let trash = provider.list_trash().await.unwrap();
        let listed: Vec<_> = trash
            .iter()
            .map(|e| (e.name.as_str(), e.metadata["kind"].as_str()))
            .collect();
        assert_eq!(
            listed,
            [("outer", "folder"), ("a.txt", "file"), ("b.txt", "file")]
        );
        provider.restore_from_trash(&id, false).await.unwrap();
        assert!(provider.exists("/a.txt").await.unwrap());
        assert_eq!(provider.empty_trash().await.unwrap(), 2);
        assert_eq!(state.lock().unwrap().files.len(), 1);
        assert!(log_of(&state).contains(&format!("PUT /api/files/{id}")));
    }

    /// The purge of a folder takes what was trashed from inside it before:
    /// the rest of the trash is emptied all the same.
    #[tokio::test]
    async fn emptying_the_trash_goes_on_after_a_folder_took_its_items() {
        let (state, mut provider) = connected().await;
        let docs = add_folder(&state, "docs", None);
        add_file(&state, "inner.txt", Some(&docs), b"i");
        add_file(&state, "other.txt", None, b"o");
        provider.delete("/docs/inner.txt").await.unwrap();
        provider.rmdir_recursive("/docs").await.unwrap();
        provider.delete("/other.txt").await.unwrap();
        assert_eq!(provider.list_trash().await.unwrap().len(), 3);
        assert_eq!(provider.empty_trash().await.unwrap(), 3);
        let fs = state.lock().unwrap();
        assert!(fs.files.is_empty() && fs.folders.is_empty());
    }

    /// A restore over a taken name says so, and not to restore a folder.
    #[tokio::test]
    async fn a_restore_over_a_taken_name_gives_the_reason_dosya_gives() {
        let (state, mut provider) = connected().await;
        let old = add_file(&state, "a.txt", None, b"old");
        provider.delete("/a.txt").await.unwrap();
        add_file(&state, "a.txt", None, b"new");
        let refused = provider.restore_from_trash(&old, false).await;
        assert!(
            matches!(refused, Err(ProviderError::Other(ref m))
                if m.contains("already exists in this folder") && !m.contains("Restore the folder")),
            "{refused:?}"
        );
        let docs = add_folder(&state, "docs", None);
        let inner = add_file(&state, "b.txt", Some(&docs), b"b");
        provider.delete("/docs/b.txt").await.unwrap();
        provider.rmdir_recursive("/docs").await.unwrap();
        let refused = provider.restore_from_trash(&inner, false).await;
        assert!(
            matches!(refused, Err(ProviderError::Other(ref m)) if m.contains("Restore the folder first")),
            "{refused:?}"
        );
    }

    /// A folder goes back where it was, or to the root when that place is
    /// gone for good. While the folder above it is in the trash, or cannot be
    /// read, nothing is restored: Dosya would put it in the root.
    #[tokio::test]
    async fn a_folder_is_not_restored_to_the_root_while_its_parent_is_in_the_trash() {
        for case in ["live", "gone", "trashed", "unreadable", "unstated"] {
            let (state, mut provider) = connected().await;
            let docs = add_folder(&state, "docs", None);
            let inner = add_folder(&state, "inner", Some(&docs));
            provider.rmdir_recursive("/docs/inner").await.unwrap();
            {
                let mut fs = state.lock().unwrap();
                match case {
                    "gone" => fs.folders.retain(|f| f.id != docs),
                    "trashed" => fs.folders[0].deleted = true,
                    "unreadable" => {
                        let read = format!("GET /api/folders/{docs}");
                        fs.on_request = Some(Arc::new(move |line, fs| {
                            if line == read {
                                fs.unavailable = 1;
                            }
                        }));
                    }
                    "unstated" => fs.bare_item_state = true,
                    _ => {}
                }
            }
            let restored = provider.restore_from_trash(&inner, true).await;
            let fs = state.lock().unwrap();
            let folder = fs.folders.iter().find(|f| f.id == inner).unwrap();
            let sent = fs.log.contains(&format!("PUT /api/folders/{inner}"));
            if matches!(case, "live" | "gone") {
                assert!(restored.is_ok(), "{case}: {restored:?}");
                let home = (case == "live").then_some(docs);
                assert!(!folder.deleted && folder.parent == home, "{case}");
                continue;
            }
            let error = restored.expect_err(case);
            let said = error.to_string();
            assert!(folder.deleted && !sent, "{case}: {:?}", fs.log);
            // The trash window tries again only what carries this mark.
            assert!(
                include_str!("../../../src/components/DosyaTrashManager.tsx")
                    .contains("const HOLDER_IN_TRASH_MARKER = 'PARENT_IN_TRASH:';")
            );
            assert_eq!(
                restore_error_text(&error).starts_with("PARENT_IN_TRASH: "),
                case == "trashed",
                "{case}: {said}"
            );
            if case == "trashed" {
                assert!(said.contains("('docs')"), "{said}");
                assert!(said.contains("restore that folder first"), "{said}");
            }
        }
    }

    /// Dosya answers 404 for a trashed file and for one that is gone: only a
    /// file the trash lists is purged.
    #[tokio::test]
    async fn a_file_neither_live_nor_in_the_trash_is_not_purged() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        provider.delete("/a.txt").await.unwrap();
        assert!(matches!(
            provider.permanently_delete_trash("file_gone", false).await,
            Err(ProviderError::NotFound(_))
        ));
        assert!(!purge_sent(&log_of(&state)));
        provider.permanently_delete_trash(&id, false).await.unwrap();
        assert!(state.lock().unwrap().files.is_empty());
    }

    #[test]
    fn a_trashed_file_counts_unless_the_row_says_it_is_not_a_root() {
        let row = |flag: Option<serde_json::Value>| {
            let mut row = serde_json::json!({ "id": "file_1", "name": "a.txt" });
            if let Some(flag) = flag {
                row["is_trash_root"] = flag;
            }
            serde_json::from_value::<FileRow>(row)
                .unwrap()
                .is_trash_item()
        };
        assert!(row(None), "Dosya leaves the flag out of file rows");
        assert!(row(Some(serde_json::json!(null))));
        assert!(row(Some(serde_json::json!(true))));
        assert!(row(Some(serde_json::json!(1))));
        assert!(!row(Some(serde_json::json!(false))));
        assert!(!row(Some(serde_json::json!(0))));
    }

    // ─── Rename, move, copy, mkdir ───

    #[tokio::test]
    async fn a_move_with_a_new_name_is_one_request_and_a_taken_name_is_refused() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        let docs = add_folder(&state, "docs", None);
        provider.rename("/a.txt", "/docs/b.txt").await.unwrap();
        let log = log_of(&state);
        assert_eq!(
            log.iter()
                .filter(|l| l.starts_with("PUT /api/files/"))
                .count(),
            1
        );
        {
            let fs = state.lock().unwrap();
            assert_eq!(fs.files[0].folder.as_deref(), Some(docs.as_str()));
            assert_eq!(fs.files[0].name, "b.txt");
        }
        add_file(&state, "c.txt", Some(&docs), b"c");
        match provider.rename("/docs/c.txt", "/docs/b.txt").await {
            Err(ProviderError::AlreadyExists(_)) => {}
            other => panic!("a taken name must be refused: {other:?}"),
        }
        let renames = log_of(&state)
            .iter()
            .filter(|l| l.ends_with("/rename"))
            .count();
        assert_eq!(renames, 1, "a 409 is not retried");
        assert_eq!(
            state
                .lock()
                .unwrap()
                .files
                .iter()
                .find(|f| f.id == id)
                .unwrap()
                .name,
            "b.txt"
        );
    }

    #[tokio::test]
    async fn a_server_copy_onto_a_taken_name_trashes_the_old_file_only_after_the_copy() {
        let (state, mut provider) = connected().await;
        add_file(&state, "src.txt", None, b"new");
        let old = add_file(&state, "dst.txt", None, b"old");
        provider.server_copy("/src.txt", "/dst.txt").await.unwrap();
        let fs = state.lock().unwrap();
        let live: Vec<_> = fs
            .files
            .iter()
            .filter(|f| !f.deleted && f.name == "dst.txt")
            .collect();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].data, b"new");
        assert!(
            fs.files.iter().any(|f| f.id == old && f.deleted),
            "the old one is in the trash"
        );
        let copy = fs.log.iter().position(|l| l.ends_with("/copy")).unwrap();
        let trash = fs
            .log
            .iter()
            .position(|l| l.contains("trash_only=1"))
            .unwrap();
        assert!(copy < trash);
    }

    #[tokio::test]
    async fn mkdir_creates_under_its_parent_and_reports_an_existing_folder() {
        let (state, mut provider) = connected().await;
        provider.mkdir("/a").await.unwrap();
        provider.mkdir("/a/b").await.unwrap();
        assert!(matches!(
            provider.mkdir("/a").await,
            Err(ProviderError::AlreadyExists(_))
        ));
        {
            let fs = state.lock().unwrap();
            let a = fs.folders.iter().find(|f| f.name == "a").unwrap();
            let b = fs.folders.iter().find(|f| f.name == "b").unwrap();
            assert_eq!(b.parent.as_deref(), Some(a.id.as_str()));
        }
        assert!(matches!(
            provider.mkdir("/a\\b").await,
            Err(ProviderError::InvalidPath(_))
        ));
    }

    // ─── Retries and errors ───

    #[tokio::test]
    async fn a_429_is_retried_after_its_retry_after() {
        let (state, mut provider) = connected().await;
        state.lock().unwrap().throttle = 1;
        let started = std::time::Instant::now();
        provider.list("/").await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "Retry-After: 1 was honoured"
        );
        let lists = log_of(&state)
            .iter()
            .filter(|l| l.starts_with("GET /api/files?"))
            .count();
        assert_eq!(lists, 2);
    }

    #[tokio::test]
    async fn a_503_on_a_read_is_retried_and_on_a_rename_is_not() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        state.lock().unwrap().unavailable = 1;
        provider.list("/").await.unwrap();
        provider.stat("/a.txt").await.unwrap();
        state.lock().unwrap().on_request = Some(Arc::new(|line, fs| {
            if line.ends_with("/rename") {
                fs.unavailable = 1;
            }
        }));
        let refused = provider.rename("/a.txt", "/b.txt").await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(
            log_of(&state)
                .iter()
                .filter(|l| l.ends_with("/rename"))
                .count(),
            1,
            "a write is not sent twice after a 5xx"
        );
    }

    #[test]
    fn errors_map_on_status_and_error_code() {
        let c = DosyaProvider::classify;
        assert!(matches!(
            c(
                401,
                r#"{"ok":false,"error":"Invalid or expired API key"}"#,
                "x"
            ),
            ProviderError::AuthenticationFailed(_)
        ));
        assert!(
            matches!(c(403, r#"{"ok":false,"error":"This API key is anchored at a folder and can only be used over WebDAV or the S3 gateway"}"#, "x"), ProviderError::PermissionDenied(m) if m.contains("WebDAV"))
        );
        assert!(matches!(c(404, "{}", "x"), ProviderError::NotFound(_)));
        assert!(matches!(
            c(
                409,
                r#"{"ok":false,"error":"A folder with this name already exists"}"#,
                "x"
            ),
            ProviderError::AlreadyExists(_)
        ));
        assert!(matches!(
            c(413, r#"{"ok":false,"error":"too big"}"#, "x"),
            ProviderError::FileTooLarge(_)
        ));
        assert!(
            matches!(c(400, r#"{"ok":false,"error":"busy","error_code":"concurrent_upload_limit","max_concurrent_uploads":5}"#, "x"), ProviderError::ServerError(m) if m.contains('5'))
        );
        assert!(matches!(
            c(
                400,
                r#"{"ok":false,"error":"x","error_code":"hash_mismatch"}"#,
                "x"
            ),
            ProviderError::TransferFailed(_)
        ));
        assert!(
            matches!(c(429, "error code: 1015", "x"), ProviderError::ServerError(m) if m.contains("1015"))
        );
        assert!(matches!(
            c(502, "<html>bad gateway</html>", "x"),
            ProviderError::ServerError(_)
        ));
        assert!(matches!(
            c(400, r#"{"ok":false,"error":"Folder is already here"}"#, "x"),
            ProviderError::Other(_)
        ));
    }

    #[tokio::test]
    async fn an_ok_false_envelope_on_a_2xx_is_an_error() {
        let resp = reqwest::Response::from(
            axum::http::Response::builder()
                .status(200)
                .body(r#"{"ok":false,"error":"Nope"}"#.to_string())
                .unwrap(),
        );
        assert!(DosyaProvider::json::<serde_json::Value>(resp, "x")
            .await
            .is_err());
    }

    // ─── Quota, share links, versions, search, hash ───

    #[tokio::test]
    async fn the_quota_is_the_workspace_storage() {
        let (_state, mut provider) = connected().await;
        let info = provider.storage_info().await.unwrap();
        assert_eq!(info.used, 1024);
        assert_eq!(info.total, 5_368_709_120);
        assert_eq!(info.free, 4_000_000_000, "as stated, not total minus used");
    }

    #[tokio::test]
    async fn a_share_link_carries_its_expiry_and_password_and_can_be_listed_and_revoked() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        add_file(&state, "b.txt", None, b"b");
        let made = provider
            .create_share_link(
                "/a.txt",
                ShareLinkOptions {
                    expires_in_secs: Some(3600),
                    password: Some("secret-pass".into()),
                    permissions: None,
                },
            )
            .await
            .unwrap();
        assert!(made.url.starts_with("https://dosya.dev/s/"));
        assert!(made.expires_at.is_some(), "the server's expiry comes back");
        let short = provider
            .create_share_link(
                "/a.txt",
                ShareLinkOptions {
                    password: Some("short".into()),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(short, Err(ProviderError::InvalidConfig(_))));
        {
            let fs = state.lock().unwrap();
            assert_eq!(fs.share_requests.len(), 1, "a short password is not sent");
            assert_eq!(fs.share_requests[0]["password"], "secret-pass");
            assert!(fs.share_requests[0]["expires_at"].is_i64());
        }
        // A live link of another file is not this file's to remove.
        provider
            .create_share_link("/b.txt", ShareLinkOptions::default())
            .await
            .unwrap();
        let other = provider.list_share_links("/b.txt").await.unwrap();
        assert!(matches!(
            provider
                .remove_share_link_by_id("/a.txt", &other[0].id)
                .await,
            Err(ProviderError::NotFound(_))
        ));
        assert_eq!(provider.list_share_links("/b.txt").await.unwrap().len(), 1);
        let links = provider.list_share_links("/a.txt").await.unwrap();
        assert_eq!(links.len(), 1);
        provider
            .remove_share_link_by_id("/a.txt", &links[0].id)
            .await
            .unwrap();
        assert!(provider
            .list_share_links("/a.txt")
            .await
            .unwrap()
            .is_empty());
        assert!(matches!(
            provider.remove_share_link_by_id("/a.txt", "sl_999").await,
            Err(ProviderError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn versions_list_current_first_download_and_restore() {
        let (state, mut provider) = connected().await;
        let local = temp_with(b"first");
        provider
            .upload(local.path().to_str().unwrap(), "/v.txt", None)
            .await
            .unwrap();
        let local = temp_with(b"second!");
        provider
            .upload(local.path().to_str().unwrap(), "/v.txt", None)
            .await
            .unwrap();
        let versions = provider.list_versions("/v.txt").await.unwrap();
        assert_eq!(versions.len(), 2);
        let id = state.lock().unwrap().files[0].id.clone();
        assert_eq!(
            versions[0].id,
            format!("{id}:2"),
            "the current version is row 0"
        );
        assert_eq!(versions[1].id, format!("{id}:1"));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("old.txt");
        provider
            .download_version("/v.txt", &versions[1].id, out.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"first");
        assert!(!state.lock().unwrap().storage_saw_auth);
        provider
            .restore_version("/v.txt", &versions[1].id)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().files[0].data, b"first");
        assert!(
            matches!(
                provider.restore_version("/v.txt", &format!("{id}:3")).await,
                Err(ProviderError::NotSupported(_))
            ),
            "the current version is the file itself"
        );
    }

    #[tokio::test]
    async fn find_searches_the_workspace_and_keeps_what_is_under_the_path() {
        let (state, mut provider) = connected().await;
        let docs = add_folder(&state, "docs", None);
        let other = add_folder(&state, "other", None);
        add_file(&state, "report.pdf", Some(&docs), b"1");
        add_file(&state, "report.txt", Some(&other), b"2");
        let found = provider.find("/docs", "report").await.unwrap();
        let paths: Vec<_> = found.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["/docs/report.pdf"]);
        let found = provider.find("/", "*.txt").await.unwrap();
        let paths: Vec<_> = found.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["/other/report.txt"]);
        assert!(log_of(&state)
            .iter()
            .any(|l| l.starts_with("GET /api/search?")));
    }

    #[tokio::test]
    async fn the_checksum_is_the_stored_sha256_and_nothing_for_a_multipart_file() {
        let (state, mut provider) = connected().await;
        add_file(&state, "small.txt", None, b"abc");
        let sums = provider.checksum("/small.txt").await.unwrap();
        assert_eq!(
            sums.get("sha256").map(String::as_str),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        let local = temp_with(&[3u8; 1500]);
        provider
            .upload(local.path().to_str().unwrap(), "/big.bin", None)
            .await
            .unwrap();
        assert!(provider.checksum("/big.bin").await.unwrap().is_empty());
    }

    #[test]
    fn names_the_server_would_change_are_refused() {
        assert!(name_refusal("ok.txt", false).is_none());
        assert!(name_refusal(" lead.txt", false).is_some());
        assert!(name_refusal("a\\b", true).is_some());
        assert!(name_refusal("tab\there", false).is_some());
        assert!(name_refusal(&"x".repeat(256), false).is_some());
        assert!(name_refusal(&"x".repeat(101), true).is_some());
        assert!(name_refusal(&"x".repeat(101), false).is_none());
    }

    #[test]
    fn tree_paths_follow_parents_and_drop_a_cycle() {
        let row = |id: &str, name: &str, parent: Option<&str>| FolderRow {
            id: id.into(),
            name: name.into(),
            parent_id: Some(parent.map(str::to_string)),
            created_at: None,
            updated_at: None,
            deleted_at: None,
            is_trash_root: false,
        };
        let paths = DosyaProvider::tree_paths(&[
            row("1", "a", None),
            row("2", "b", Some("1")),
            row("3", "x", Some("4")),
            row("4", "y", Some("3")),
        ]);
        assert_eq!(paths.get("2").map(String::as_str), Some("/a/b"));
        assert!(!paths.contains_key("3"));
    }

    // ─── Review Giove 3: wrong-item purges, lost slots, partial views ───

    /// D1: a trash command acts on one id of its own kind; an empty id or
    /// one of the other kind is refused before any request.
    #[tokio::test]
    async fn the_trash_commands_name_one_id_of_their_kind_and_refuse_any_other() {
        let (state, mut provider) = connected().await;
        let file = add_file(&state, "a.txt", None, b"a");
        let folder = add_folder(&state, "docs", None);
        provider.delete("/a.txt").await.unwrap();
        provider.rmdir_recursive("/docs").await.unwrap();
        let before = log_of(&state).len();
        for (id, is_folder) in [
            ("", false),
            ("", true),
            ("file_", false),
            (folder.as_str(), false),
            (file.as_str(), true),
        ] {
            assert!(
                matches!(
                    provider.permanently_delete_trash(id, is_folder).await,
                    Err(ProviderError::InvalidPath(_))
                ),
                "purge of {id:?} as folder={is_folder}"
            );
            assert!(
                matches!(
                    provider.restore_from_trash(id, is_folder).await,
                    Err(ProviderError::InvalidPath(_))
                ),
                "restore of {id:?} as folder={is_folder}"
            );
        }
        assert_eq!(log_of(&state).len(), before, "nothing was sent");
        assert_eq!(state.lock().unwrap().files.len(), 1);
        assert_eq!(state.lock().unwrap().folders.len(), 1);
    }

    /// D2.1: a parent that is not there is not the root.
    #[tokio::test]
    async fn a_purge_of_a_trashed_path_never_takes_the_root_for_a_missing_parent() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "x.txt", None, b"x");
        provider.delete("/x.txt").await.unwrap();
        assert!(!provider.delete_permanent("/gone/x.txt").await.unwrap());
        assert!(
            state.lock().unwrap().files.iter().any(|f| f.id == id),
            "the root-level x.txt is still in the trash"
        );
    }

    /// D2.2: a trash row that does not say where it was is not taken for a
    /// root-level item.
    #[tokio::test]
    async fn a_trash_row_that_does_not_say_where_it_was_is_not_purged_by_path() {
        let (state, mut provider) = connected().await;
        let docs = add_folder(&state, "docs", None);
        let id = add_file(&state, "x.txt", Some(&docs), b"x");
        provider.delete("/docs/x.txt").await.unwrap();
        state.lock().unwrap().trash_rows_without_parent = true;
        assert!(
            !provider.delete_permanent("/x.txt").await.unwrap(),
            "a path that never held it"
        );
        assert!(
            !provider.delete_permanent("/docs/x.txt").await.unwrap(),
            "a row without its parent cannot be told apart from another"
        );
        let held = |state: &Shared| state.lock().unwrap().files.iter().any(|f| f.id == id);
        assert!(held(&state));
        state.lock().unwrap().trash_rows_without_parent = false;
        assert!(!provider.delete_permanent("/x.txt").await.unwrap());
        assert!(provider.delete_permanent("/docs/x.txt").await.unwrap());
        assert!(!held(&state));
    }

    /// D2.3: two trashed generations of one name: by path neither is
    /// purged; with the identity captured before the delete, exactly that
    /// one is.
    #[tokio::test]
    async fn a_purge_with_the_captured_identity_takes_that_item_and_no_other_of_its_name() {
        let (state, mut provider) = connected().await;
        let older = add_file(&state, "x.txt", None, b"old");
        provider.delete("/x.txt").await.unwrap();
        let newer = add_file(&state, "x.txt", None, b"new");
        let captured = provider
            .capture_trash_identities(&["/x.txt".to_string()])
            .await;
        assert_eq!(captured.len(), 1);
        let identity = captured.into_iter().next().unwrap().unwrap();
        assert_eq!(identity.as_deref(), Some(newer.as_str()));
        provider.delete("/x.txt").await.unwrap();
        assert!(
            !provider.delete_permanent("/x.txt").await.unwrap(),
            "two trashed x.txt at the root: the path names neither"
        );
        assert!(provider
            .delete_permanent_with_identity("/x.txt", identity.as_deref())
            .await
            .unwrap());
        let fs = state.lock().unwrap();
        assert!(fs.files.iter().any(|f| f.id == older && f.deleted));
        assert!(!fs.files.iter().any(|f| f.id == newer));
        let log = fs.log.clone();
        assert!(log.contains(&format!("DELETE /api/files/{newer}")));
        assert!(!log.contains(&format!("DELETE /api/files/{older}")));
    }

    /// D3: a 429 on `complete` is a refusal: sent again after its
    /// `Retry-After`, and the upload lands without losing its parts.
    #[tokio::test]
    async fn a_429_on_complete_is_sent_again_and_the_upload_lands() {
        let (state, mut provider) = connected().await;
        state.lock().unwrap().throttle_complete = 2;
        let data: Vec<u8> = (0..2_300u32).map(|i| (i % 251) as u8).collect();
        let local = temp_with(&data);
        provider
            .upload(local.path().to_str().unwrap(), "/large.bin", None)
            .await
            .unwrap();
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert_eq!(fs.files[0].data, data);
        let completes = fs.log.iter().filter(|l| l.ends_with("/complete")).count();
        assert_eq!(completes, 3, "two refusals, then the one that went through");
        assert!(
            !fs.log.iter().any(|l| l.starts_with("DELETE /api/upload/")),
            "the session was not released: {:?}",
            fs.log
        );
        assert!(
            fs.mtimes[0].is_some(),
            "the mtime rides on the resent complete"
        );
    }

    /// Upload `data` and drop the upload, as a cancel does, once `reached`
    /// says so.
    async fn upload_dropped_when(
        provider: &mut DosyaProvider,
        data: &[u8],
        reached: impl Fn() -> bool,
    ) {
        let local = temp_with(data);
        let wait = async {
            while !reached() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            ended = provider.upload(local.path().to_str().unwrap(), "/f.bin", None) => {
                panic!("the upload was not in flight: {ended:?}")
            }
            got = tokio::time::timeout(Duration::from_secs(20), wait) => {
                got.expect("the upload never got to the point of the cancel")
            }
        }
    }

    /// Whether the session is released within five seconds.
    async fn released(state: &Shared) -> bool {
        for _ in 0..250 {
            if sent(state, "DELETE /api/upload/upl_") > 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// A Stop pressed while a refused last request waits to go again, in a
    /// copy from another server, ends the wait: it is not sent again.
    #[tokio::test]
    async fn a_stop_ends_the_wait_of_a_refused_last_request() {
        use crate::providers::copy_stop::{fixture::Seen, stoppable};
        for (size, stores) in [
            (5, "PUT /api/upload/upl_"),
            (1_500, "POST /api/upload/upl_"),
        ] {
            let (state, mut provider) = connected().await;
            let seen = Arc::new(Seen::default());
            let stop = Arc::clone(&seen);
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                if line.starts_with(stores) {
                    stop.press_stop();
                    fs.throttle = 1;
                }
            }));
            let local = temp_with(&vec![7u8; size]);
            let upload = provider.upload(local.path().to_str().unwrap(), "/f.bin", None);
            let ended = stoppable(seen.as_ref(), upload).await;
            assert!(
                matches!(ended, Err(ProviderError::Cancelled)),
                "{stores}: {ended:?}"
            );
            assert_eq!(sent(&state, stores), 1, "{:?}", log_of(&state));
            assert!(state.lock().unwrap().files.is_empty(), "{stores}");
        }
    }

    /// The checksum of the stored file is compared, in either letter case,
    /// and shown only when it is one: any other text is refused unseen.
    #[tokio::test]
    async fn a_checksum_that_is_not_one_is_refused_and_not_shown() {
        use sha2::{Digest, Sha256};
        let (state, mut provider) = connected().await;
        let local = temp_with(b"hello");
        let path = local.path().to_str().unwrap().to_string();
        let true_hash = hex::encode(Sha256::digest(b"hello"));
        let other = "a".repeat(64);
        for (stored, said) in [
            (true_hash.to_uppercase(), None),
            (other.clone(), Some("checksum mismatch")),
            (
                "dos_EXAMPLE01234567890123456789".to_string(),
                Some("not a SHA-256"),
            ),
        ] {
            state.lock().unwrap().stored_hash = Some(stored.clone());
            let uploaded = provider.upload(&path, "/hello.txt", None).await;
            match said {
                None => uploaded.unwrap(),
                Some(why) => {
                    let error = uploaded.unwrap_err().to_string();
                    assert!(error.contains(why), "{stored}: {error}");
                    assert_eq!(error.contains(&stored), stored == other, "{error}");
                }
            }
        }
    }

    /// D4: an upload dropped by a cancel before the request that stores it
    /// releases its session.
    #[tokio::test]
    async fn a_cancelled_upload_releases_its_session() {
        let (state, mut provider) = connected().await;
        state.lock().unwrap().stall = Some("part");
        upload_dropped_when(&mut provider, &[7u8; 1_500], || {
            sent(&state, "PUT /api/upload/upl_") > 0
        })
        .await;
        assert!(released(&state).await, "no release: {:?}", log_of(&state));
        assert!(state.lock().unwrap().sessions.is_empty());
        assert!(!provider.finish_was_in_flight());
    }

    /// Dropped while the request that stores it is on its way, an upload may
    /// be stored: its session is not deleted, and the outcome is not known.
    #[tokio::test]
    async fn an_upload_cancelled_while_it_is_stored_keeps_its_session() {
        for (stall, size, stores) in [
            ("single", 5, "PUT /api/upload/upl_"),
            ("complete", 1_500, "POST /api/upload/upl_"),
        ] {
            let (state, mut provider) = connected().await;
            state.lock().unwrap().stall = Some(stall);
            let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
            assert!(provider.abort_after_finish_is_unsafe());
            provider.set_finish_dispatch_signal(Some(Arc::clone(&signal)));
            upload_dropped_when(&mut provider, &vec![7u8; size], || sent(&state, stores) > 0).await;
            assert!(provider.finish_was_in_flight(), "{stall}");
            assert!(signal.load(std::sync::atomic::Ordering::SeqCst), "{stall}");
            assert!(
                !provider.clone_worker().finish_was_in_flight(),
                "{stall}: another session shares the mark"
            );
            // A release would be on its way by now.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(sent(&state, "DELETE "), 0, "{stall}");
            assert_eq!(state.lock().unwrap().sessions.len(), 1, "{stall}");

            // The next upload of the same session starts with the mark down.
            state.lock().unwrap().stall = None;
            let local = temp_with(b"next");
            provider
                .upload(local.path().to_str().unwrap(), "/next.txt", None)
                .await
                .unwrap();
            assert!(!provider.finish_was_in_flight(), "{stall}");
        }
    }

    /// A refusal (429) is a definite answer: an upload dropped while it waits
    /// to send again stored nothing, and releases its session.
    #[tokio::test]
    async fn an_upload_cancelled_after_a_refusal_releases_its_session() {
        for (size, stores) in [
            (5, "PUT /api/upload/upl_"),
            (1_500, "POST /api/upload/upl_"),
        ] {
            let (state, mut provider) = connected().await;
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                if line.starts_with(stores) {
                    fs.throttle = 1;
                }
            }));
            let mark = provider.finish.clone();
            upload_dropped_when(&mut provider, &vec![7u8; size], || {
                sent(&state, stores) > 0 && !mark.is_up()
            })
            .await;
            assert!(!provider.finish_was_in_flight(), "{stores}");
            assert!(released(&state).await, "{stores}: {:?}", log_of(&state));
        }
    }

    /// D5: a link asked with an expiry never comes back without it, later
    /// than asked or already expired: it is revoked and the call fails. An
    /// earlier expiry (a workspace cap) is kept.
    #[tokio::test]
    async fn a_share_link_without_the_expiry_asked_is_revoked_and_refused() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        let now = chrono::Utc::now().timestamp();
        let hour = ShareLinkOptions {
            expires_in_secs: Some(3600),
            ..Default::default()
        };
        for returned in [
            serde_json::Value::Null,
            serde_json::json!(now + 10 * 86_400),
            serde_json::json!(now + 86_400),
            serde_json::json!(1),
            serde_json::json!((now + 3600) * 1000),
        ] {
            state.lock().unwrap().share_expiry = Some(returned.clone());
            let made = provider.create_share_link("/a.txt", hour.clone()).await;
            assert!(
                matches!(made, Err(ProviderError::ServerError(ref m)) if m.contains("revoked")),
                "{returned}: {made:?}"
            );
        }
        assert!(
            provider
                .list_share_links("/a.txt")
                .await
                .unwrap()
                .is_empty(),
            "every such link was revoked"
        );
        state.lock().unwrap().share_expiry = Some(serde_json::json!(now + 1800));
        let capped = provider
            .create_share_link("/a.txt", hour.clone())
            .await
            .unwrap();
        assert!(capped.expires_at.is_some());
        state.lock().unwrap().share_expiry = Some(serde_json::Value::Null);
        provider
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap();
        assert_eq!(provider.list_share_links("/a.txt").await.unwrap().len(), 2);
    }

    /// A link asked with a password never comes back open: one whose answer
    /// does not say it is protected is revoked and the call fails.
    #[tokio::test]
    async fn a_share_link_without_the_password_asked_is_revoked_and_refused() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        let with_password = ShareLinkOptions {
            password: Some("secret-pass".into()),
            ..Default::default()
        };
        for said in [
            serde_json::Value::Null,
            serde_json::json!(false),
            serde_json::json!(0),
        ] {
            state.lock().unwrap().share_protected = Some(said.clone());
            let made = provider
                .create_share_link("/a.txt", with_password.clone())
                .await;
            assert!(
                matches!(made, Err(ProviderError::ServerError(ref m))
                    if m.contains("without the password asked") && m.contains("so it was revoked")),
                "{said}: {made:?}"
            );
        }
        assert!(
            state.lock().unwrap().links.iter().all(|l| l.2),
            "a link was left open"
        );
        // Without a password asked nothing is expected of the answer.
        provider
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap();
        for said in [serde_json::json!(true), serde_json::json!(1)] {
            state.lock().unwrap().share_protected = Some(said);
            provider
                .create_share_link("/a.txt", with_password.clone())
                .await
                .unwrap();
        }
    }

    /// A link whose answer is lost, cut short, not Dosya's or a server error
    /// may exist without the password or the expiry asked: it is asked once,
    /// and the error sends to the links of the item. A refusal stays one.
    #[tokio::test]
    async fn a_share_link_without_a_readable_answer_is_unconfirmed() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        let asked = ShareLinkOptions {
            expires_in_secs: Some(3600),
            password: Some("secret-pass".into()),
            ..Default::default()
        };
        for (status, body, known) in [
            (201, r#"{"ok":true,"link":{"id":"sl_1""#, false),
            (201, "secret-pass", false),
            (200, r#"{"ok":true}"#, false),
            (502, "Bad Gateway", false),
            (500, r#"{"ok":false,"error":"secret-pass"}"#, false),
            (400, r#"{"ok":false,"error":"no"}"#, true),
            (200, r#"{"ok":false,"error":"no"}"#, true),
        ] {
            state.lock().unwrap().share_refusal = Some((status, body.into()));
            let before = state.lock().unwrap().share_requests.len();
            let error = provider
                .create_share_link("/a.txt", asked.clone())
                .await
                .unwrap_err();
            assert_eq!(
                crate::providers::was_applied(&error),
                !known,
                "{status} {body}: {error}"
            );
            let said = error.to_string();
            assert_eq!(said.contains("check the share links"), !known, "{said}");
            assert!(!said.contains("secret-pass"), "{said}");
            assert_eq!(
                state.lock().unwrap().share_requests.len(),
                before + 1,
                "{status} {body}: asked once"
            );
        }
    }

    /// The same when the connection ends without an answer.
    #[tokio::test]
    async fn a_share_link_whose_answer_never_comes_is_unconfirmed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        // Every request reaches the double but the one that makes the link.
        let double = provider.api_base.clone();
        let double = double
            .trim_start_matches("http://")
            .trim_end_matches("/api")
            .to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        provider.api_base = format!("http://{}/api", listener.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let (seen, double) = (Arc::clone(&seen), double.clone());
                tokio::spawn(async move {
                    let mut server = tokio::net::TcpStream::connect(double).await.unwrap();
                    let (mut request, mut answer) = ([0u8; 8192], [0u8; 8192]);
                    loop {
                        tokio::select! {
                            read = client.read(&mut request) => {
                                let read = read.unwrap_or(0);
                                if request[..read].starts_with(b"POST ") {
                                    seen.fetch_add(1, Ordering::SeqCst);
                                    return;
                                }
                                if read == 0 || server.write_all(&request[..read]).await.is_err() {
                                    return;
                                }
                            }
                            read = server.read(&mut answer) => {
                                let read = read.unwrap_or(0);
                                if read == 0 || client.write_all(&answer[..read]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        let error = provider
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(crate::providers::was_applied(&error), "{error}");
        assert!(
            error.to_string().contains("check the share links"),
            "{error}"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1, "asked once");
    }

    /// The password of a link never shows in an error, however the server
    /// repeats it, also where the shared scrub cuts a long text; the rest of
    /// its reason does.
    #[tokio::test]
    async fn a_refused_share_link_does_not_show_its_password() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        let password = "hunter\"2/%pass";
        let quoted = serde_json::to_string(password).unwrap();
        let inside = &quoted[1..quoted.len() - 1];
        let long = "weak words ".repeat(17);
        for (status, body, reason) in [
            (
                400,
                format!(r#"{{"ok":false,"error":"weak password {inside} refused"}}"#),
                "weak password",
            ),
            (
                200,
                format!(r#"{{"ok":false,"error":"weak password {inside} refused"}}"#),
                "weak password",
            ),
            (
                400,
                format!(r#"{{"ok":false,"error":"{long}{inside}"}}"#),
                "weak words",
            ),
            (400, format!("weak password {password} refused"), "a.txt"),
        ] {
            state.lock().unwrap().share_refusal = Some((status, body.clone()));
            let said = provider
                .create_share_link(
                    "/a.txt",
                    ShareLinkOptions {
                        password: Some(password.into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(!said.contains("hunter"), "{body}: {said}");
            assert!(said.contains(reason), "{body}: {said}");
        }
    }

    /// D6: an answer without `pagination` is read on until a short page;
    /// one that repeats a full page is an error, never a cut listing.
    #[tokio::test]
    async fn a_listing_without_pagination_reads_on_until_a_short_page() {
        let (state, mut provider) = connected().await;
        state.lock().unwrap().no_pagination = true;
        let count = LIST_PER_PAGE as usize + 1;
        for i in 0..count {
            add_file(&state, &format!("f{i:04}.txt"), None, b"x");
        }
        assert_eq!(provider.list("/").await.unwrap().len(), count);
        state.lock().unwrap().ignore_page = true;
        let err = provider.list("/").await.unwrap_err();
        assert!(
            matches!(err, ProviderError::ServerError(ref m) if m.contains("not complete")),
            "{err:?}"
        );
    }

    // ─── Review Giove 3, second round: D7 to D9 ───

    /// The id of the folder called `name` under `parent`, in the double.
    fn folder_named(state: &Shared, name: &str, parent: Option<&str>) -> String {
        let fs = state.lock().unwrap();
        fs.folders
            .iter()
            .find(|f| f.name == name && f.parent.as_deref() == parent)
            .map(|f| f.id.clone())
            .unwrap()
    }

    /// Another client renames folder `id` to `to`.
    fn moved_away(state: &Shared, id: &str, to: &str) {
        let mut fs = state.lock().unwrap();
        fs.folders.iter_mut().find(|f| f.id == id).unwrap().name = to.into();
    }

    /// An edit of a file already there uploaded all of it and then failed: the
    /// rename refuses a taken name. It asks first, and with the opt-in the old
    /// file is set aside and trashed.
    #[tokio::test]
    async fn an_edit_asks_before_it_uploads_and_then_replaces_the_file() {
        use crate::providers::{ensure_edit_can_replace, StagedPublish};
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        let old = add_file(&state, "f.txt", Some(&a), b"old");
        add_file(&state, "f.tmp", Some(&a), b"new");
        let refused = ensure_edit_can_replace(&mut provider, "/a/f.txt", false, "--opt-in").await;
        let Err(ProviderError::NotSupported(why)) = refused else {
            panic!("{refused:?}");
        };
        assert!(why.contains("--opt-in"), "{why}");
        let allowed = ensure_edit_can_replace(&mut provider, "/a/f.txt", true, "--opt-in").await;
        assert!(matches!(allowed, Ok(StagedPublish::Replace)), "{allowed:?}");
        assert!(
            log_of(&state).iter().all(|l| l.starts_with("GET ")),
            "nothing was written: {:?}",
            log_of(&state)
        );
        provider.replace("/a/f.tmp", "/a/f.txt").await.unwrap();
        let fs = state.lock().unwrap();
        let live: Vec<_> = fs
            .files
            .iter()
            .filter(|f| !f.deleted)
            .map(|f| (f.name.as_str(), f.data.as_slice()))
            .collect();
        assert_eq!(live, [("f.txt", b"new".as_slice())]);
        assert!(fs.files.iter().any(|f| f.id == old && f.deleted));
    }

    /// The name a replaced item waits under holds the marker and the start of
    /// its own name, and never more characters than Dosya stores: a file or a
    /// folder with the longest name is replaced like any other.
    #[tokio::test]
    async fn an_item_with_the_longest_name_is_replaced() {
        for is_folder in [false, true] {
            let max = name_max_chars(is_folder);
            // Cut at the limit, the second one would end with a space, which
            // Dosya trims.
            let spaced = format!("{} {}", "\u{e9}".repeat(max - 28), "b".repeat(27));
            for name in ["\u{e9}".repeat(max), spaced] {
                assert_eq!(name.chars().count(), max);
                let (state, mut provider) = connected().await;
                let (old, new) = if is_folder {
                    (
                        add_folder(&state, &name, None),
                        add_folder(&state, "new", None),
                    )
                } else {
                    (
                        add_file(&state, &name, None, b"old"),
                        add_file(&state, "new", None, b"new"),
                    )
                };
                provider
                    .replace("/new", &format!("/{name}"))
                    .await
                    .unwrap_or_else(|e| panic!("folder {is_folder}, {name}: {e}"));
                let fs = state.lock().unwrap();
                let item = |id: &str| {
                    let folder = fs.folders.iter().find(|f| f.id == id);
                    let file = fs.files.iter().find(|f| f.id == id);
                    folder
                        .map(|f| (f.name.clone(), f.deleted))
                        .or_else(|| file.map(|f| (f.name.clone(), f.deleted)))
                        .unwrap()
                };
                assert_eq!(item(&new), (name.clone(), false));
                let (aside, deleted) = item(&old);
                assert!(deleted, "{aside}");
                assert_eq!(name_refusal(&aside, is_folder), None, "{aside}");
                let rest = aside
                    .strip_prefix(".aeroftp-replaced-")
                    .expect("the marker");
                let (id, kept) = rest.split_once('.').expect("the id");
                assert!(id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit()));
                assert!(!kept.is_empty() && name.starts_with(kept), "{aside}");
            }
        }
    }

    /// D7: a copy onto itself sends nothing that writes.
    #[tokio::test]
    async fn a_server_copy_onto_itself_changes_nothing() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        provider.server_copy("/a.txt", "/a.txt").await.unwrap();
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert!(fs.files[0].id == id && !fs.files[0].deleted);
        assert!(
            !fs.log.iter().any(|l| l.starts_with("POST ")
                || l.starts_with("PUT ")
                || l.starts_with("DELETE ")),
            "{:?}",
            fs.log
        );
    }

    /// D7: a file move whose `name` the server ignored ends under the name
    /// asked; one it applied without saying so sends no rename.
    #[tokio::test]
    async fn a_file_move_checks_that_the_server_applied_the_name() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        let docs = add_folder(&state, "docs", None);
        {
            let mut fs = state.lock().unwrap();
            fs.move_ignores_name = true;
            fs.move_reply_without_name = true;
        }
        provider.rename("/a.txt", "/docs/b.txt").await.unwrap();
        {
            let fs = state.lock().unwrap();
            let file = fs.files.iter().find(|f| f.id == id).unwrap();
            assert_eq!(file.folder.as_deref(), Some(docs.as_str()));
            assert_eq!(file.name, "b.txt", "the name asked, not the old one");
        }
        state.lock().unwrap().move_ignores_name = false;
        provider.rename("/docs/b.txt", "/c.txt").await.unwrap();
        let log = log_of(&state);
        assert_eq!(
            log.iter()
                .filter(|l| **l == format!("PUT /api/files/{id}/rename"))
                .count(),
            1,
            "only the move the server got wrong is followed by a rename: {log:?}"
        );
        assert_eq!(state.lock().unwrap().files[0].name, "c.txt");
    }

    /// A move whose server kept the old name, to a folder where the name
    /// asked is taken, leaves the item where it was; when it cannot go back
    /// the error says where it is.
    #[tokio::test]
    async fn a_move_that_cannot_take_its_name_goes_back() {
        for is_folder in [false, true] {
            for returns in [true, false] {
                let (state, mut provider) = connected().await;
                let docs = add_folder(&state, "docs", None);
                let (id, from, to) = if is_folder {
                    add_folder(&state, "b", Some(&docs));
                    (add_folder(&state, "a", None), "/a", "/docs/b")
                } else {
                    add_file(&state, "b", Some(&docs), b"other");
                    (add_file(&state, "a", None, b"a"), "/a", "/docs/b")
                };
                {
                    let mut fs = state.lock().unwrap();
                    fs.move_ignores_name = true;
                    let renamed = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    fs.on_request = Some(Arc::new(move |line, fs| {
                        if line.ends_with("/rename") {
                            renamed.store(true, std::sync::atomic::Ordering::SeqCst);
                        } else if !returns
                            && line.ends_with("/move")
                            && renamed.load(std::sync::atomic::Ordering::SeqCst)
                        {
                            fs.unavailable = 1;
                        }
                    }));
                }
                let case = format!("folder {is_folder}, returns {returns}");
                let error = provider.rename(from, to).await.unwrap_err();
                let (name, holder) = {
                    let fs = state.lock().unwrap();
                    if is_folder {
                        let f = fs.folders.iter().find(|f| f.id == id).unwrap();
                        (f.name.clone(), f.parent.clone())
                    } else {
                        let f = fs.files.iter().find(|f| f.id == id).unwrap();
                        (f.name.clone(), f.folder.clone())
                    }
                };
                assert_eq!(name, "a", "{case}");
                if returns {
                    assert_eq!(holder, None, "{case}: not where it was");
                    assert!(
                        matches!(error, ProviderError::AlreadyExists(_)),
                        "{case}: {error:?}"
                    );
                    assert!(provider.exists("/a").await.unwrap(), "{case}");
                } else {
                    assert_eq!(holder.as_deref(), Some(docs.as_str()), "{case}");
                    assert!(
                        error.to_string().contains("it is now at '/docs/a'"),
                        "{case}: {error}"
                    );
                }
            }
        }
    }

    /// D7: a folder-move reply without `name` sends no rename when the
    /// server applied the name, and one when it did not.
    #[tokio::test]
    async fn a_folder_move_reply_without_a_name_sends_no_extra_rename() {
        let (state, mut provider) = connected().await;
        let x = add_folder(&state, "x", None);
        add_folder(&state, "docs", None);
        state.lock().unwrap().move_reply_without_name = true;
        provider.rename("/x", "/docs/y").await.unwrap();
        let rename = format!("PUT /api/folders/{x}/rename");
        assert!(!log_of(&state).contains(&rename), "{:?}", log_of(&state));
        assert_eq!(
            folder_named(&state, "y", Some(&folder_named(&state, "docs", None))),
            x
        );
        state.lock().unwrap().move_ignores_name = true;
        provider.rename("/docs/y", "/z").await.unwrap();
        assert!(log_of(&state).contains(&rename));
        assert_eq!(folder_named(&state, "z", None), x);
        assert!(provider.exists("/z").await.unwrap());
    }

    /// D7: `rmdir_recursive` walks the way again, so a folder another client
    /// moved after it was cached is not the tree sent to the trash.
    #[tokio::test]
    async fn rmdir_recursive_walks_the_way_again_before_trashing_a_tree() {
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        let old_docs = add_folder(&state, "docs", Some(&a));
        provider.list("/a/docs").await.unwrap();
        assert_eq!(
            provider.paths.get("/a").as_deref(),
            Some(a.as_str()),
            "/a must be cached before it moves"
        );
        moved_away(&state, &a, "b");
        let new_a = add_folder(&state, "a", None);
        let new_docs = add_folder(&state, "docs", Some(&new_a));
        provider.rmdir_recursive("/a/docs").await.unwrap();
        let fs = state.lock().unwrap();
        let deleted = |id: &str| fs.folders.iter().find(|f| f.id == id).unwrap().deleted;
        assert!(deleted(&new_docs), "the folder at /a/docs now");
        assert!(!deleted(&old_docs), "/b/docs is not touched");
    }

    /// D7: the overwrite of `server_copy` finds the file in the way by a
    /// fresh walk before it trashes it.
    #[tokio::test]
    async fn a_server_copy_overwrite_walks_the_way_again_before_trashing() {
        let (state, mut provider) = connected().await;
        add_file(&state, "s.txt", None, b"new");
        let a = add_folder(&state, "a", None);
        let old = add_file(&state, "t.txt", Some(&a), b"old");
        provider.list("/a").await.unwrap();
        assert_eq!(
            provider.paths.get("/a").as_deref(),
            Some(a.as_str()),
            "/a must be cached before it moves"
        );
        moved_away(&state, &a, "b");
        let new_a = add_folder(&state, "a", None);
        let current = add_file(&state, "t.txt", Some(&new_a), b"current");
        provider.server_copy("/s.txt", "/a/t.txt").await.unwrap();
        let fs = state.lock().unwrap();
        let file = |id: &str| fs.files.iter().find(|f| f.id == id).unwrap();
        assert!(
            file(&current).deleted,
            "the file at /a/t.txt now is replaced"
        );
        assert!(!file(&old).deleted, "/b/t.txt is not touched");
        let live: Vec<_> = fs
            .files
            .iter()
            .filter(|f| {
                !f.deleted && f.name == "t.txt" && f.folder.as_deref() == Some(new_a.as_str())
            })
            .collect();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].data, b"new");
    }

    /// Gral G2: delete and rmdir find the item where the path is now. With
    /// `/a` cached, moved to `/b` by another client and created again, the
    /// file and the folder of `/b` are not the ones touched, and the folder
    /// is found empty or not by the id about to be trashed.
    #[tokio::test]
    async fn delete_and_rmdir_act_on_the_path_as_it_is_now() {
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        let old_x = add_file(&state, "x.txt", Some(&a), b"old");
        let old_d = add_folder(&state, "d", Some(&a));
        provider.list("/a").await.unwrap();
        assert_eq!(
            provider.paths.get("/a").as_deref(),
            Some(a.as_str()),
            "/a must be cached before it moves"
        );
        moved_away(&state, &a, "b");
        let new_a = add_folder(&state, "a", None);
        let new_x = add_file(&state, "x.txt", Some(&new_a), b"new");
        let new_d = add_folder(&state, "d", Some(&new_a));
        add_file(&state, "inside.txt", Some(&new_d), b"i");
        provider.delete("/a/x.txt").await.unwrap();
        let refused = provider.rmdir("/a/d").await;
        assert!(
            refused.is_err(),
            "the folder at /a/d now is not empty: {refused:?}"
        );
        let fs = state.lock().unwrap();
        let file = |id: &str| fs.files.iter().find(|f| f.id == id).unwrap().deleted;
        let folder = |id: &str| fs.folders.iter().find(|f| f.id == id).unwrap().deleted;
        assert!(file(&new_x), "the file at /a/x.txt now");
        assert!(!file(&old_x), "/b/x.txt is not touched");
        assert!(!folder(&old_d), "/b/d is not trashed for /a/d");
        assert!(!folder(&new_d));
    }

    /// Gral G3: a copy and an upload resolve their folders where they are
    /// now: the copy lands in the `/a` of now even when the old one has no
    /// file in the way, reads the source of now, and an upload does not add
    /// a version to a file of the folder that moved.
    #[tokio::test]
    async fn copies_and_uploads_resolve_their_folders_where_they_are_now() {
        let (state, mut provider) = connected().await;
        add_file(&state, "s.txt", None, b"root source");
        let a = add_folder(&state, "a", None);
        let old_src = add_file(&state, "in.txt", Some(&a), b"old source");
        let old_u = add_file(&state, "u.txt", Some(&a), b"old upload target");
        provider.list("/a").await.unwrap();
        assert_eq!(
            provider.paths.get("/a").as_deref(),
            Some(a.as_str()),
            "/a must be cached before it moves"
        );
        moved_away(&state, &a, "b");
        let new_a = add_folder(&state, "a", None);
        add_file(&state, "in.txt", Some(&new_a), b"new source");
        provider.server_copy("/s.txt", "/a/t.txt").await.unwrap();
        provider.server_copy("/a/in.txt", "/out.txt").await.unwrap();
        let local = temp_with(b"uploaded");
        provider
            .upload(local.path().to_str().unwrap(), "/a/u.txt", None)
            .await
            .unwrap();
        let fs = state.lock().unwrap();
        let live_in = |folder: Option<&str>, name: &str| {
            fs.files
                .iter()
                .filter(|f| !f.deleted && f.folder.as_deref() == folder && f.name == name)
                .map(|f| f.data.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(live_in(Some(&new_a), "t.txt"), [b"root source".to_vec()]);
        assert!(live_in(Some(&a), "t.txt").is_empty(), "nothing lands in /b");
        assert_eq!(live_in(None, "out.txt"), [b"new source".to_vec()]);
        assert_eq!(live_in(Some(&new_a), "u.txt"), [b"uploaded".to_vec()]);
        let old = fs.files.iter().find(|f| f.id == old_u).unwrap();
        assert_eq!(
            (old.version, old.data.as_slice()),
            (1, b"old upload target".as_slice())
        );
        assert!(fs.files.iter().any(|f| f.id == old_src && !f.deleted));
    }

    /// Gral G4: a worker's late answer writes the id of a folder that moved
    /// into the shared cache while a purge reads the trash. The purge never
    /// reads the cache, so of two trashed `x.txt` it purges the one that was
    /// at `/a/b/x.txt` and not the one of the folder now at `/elsewhere/b`.
    #[tokio::test]
    async fn a_late_answer_in_the_shared_cache_does_not_steer_a_purge() {
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        let old_b = add_folder(&state, "b", Some(&a));
        let old_x = add_file(&state, "x.txt", Some(&old_b), b"old");
        // Another client moves `/a/b` into `/elsewhere` and makes a new one.
        let elsewhere = add_folder(&state, "elsewhere", None);
        let new_b = add_folder(&state, "b", Some(&a));
        let new_x = add_file(&state, "x.txt", Some(&new_b), b"new");
        {
            let mut fs = state.lock().unwrap();
            fs.folders
                .iter_mut()
                .find(|f| f.id == old_b)
                .unwrap()
                .parent = Some(elsewhere);
            for f in fs.files.iter_mut() {
                f.deleted = true;
            }
        }
        let worker_cache = provider.clone_worker().paths.clone();
        let stale = old_b.clone();
        let late = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let landed = Arc::clone(&late);
        state.lock().unwrap().on_request = Some(Arc::new(move |line, _fs| {
            if line.contains("deleted=1") {
                worker_cache.insert("/a/b".into(), stale.clone());
                landed.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        assert!(provider.delete_permanent("/a/b/x.txt").await.unwrap());
        assert!(
            late.load(std::sync::atomic::Ordering::SeqCst),
            "the late answer never came"
        );
        let fs = state.lock().unwrap();
        assert!(
            fs.files.iter().any(|f| f.id == old_x),
            "the file of the folder that moved stays"
        );
        assert!(
            !fs.files.iter().any(|f| f.id == new_x),
            "the file that was at /a/b/x.txt is purged"
        );
    }

    /// Gral G5: a purge by path that finds the item in a trash list read
    /// before another client restored it reads the item again and keeps
    /// it, with and without the identity captured before the delete, for a
    /// file and a folder.
    #[tokio::test]
    async fn a_purge_by_path_keeps_an_item_restored_after_the_trash_list() {
        for folder in [false, true] {
            for with_identity in [false, true] {
                let (state, mut provider) = connected().await;
                let id = if folder {
                    add_folder(&state, "docs", None)
                } else {
                    add_file(&state, "a.txt", None, b"a")
                };
                let path = if folder { "/docs" } else { "/a.txt" };
                let identity = provider
                    .capture_trash_identities(&[path.to_string()])
                    .await
                    .remove(0)
                    .unwrap();
                assert_eq!(identity.as_deref(), Some(id.as_str()));
                if folder {
                    provider.rmdir_recursive(path).await.unwrap();
                } else {
                    provider.delete(path).await.unwrap();
                }
                // Restored right after the trash listing is answered.
                let restored = id.clone();
                let listed = Arc::new(std::sync::atomic::AtomicBool::new(false));
                state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                    if listed.load(std::sync::atomic::Ordering::SeqCst) {
                        for f in fs.files.iter_mut().filter(|f| f.id == restored) {
                            f.deleted = false;
                        }
                        for f in fs.folders.iter_mut().filter(|f| f.id == restored) {
                            f.deleted = false;
                        }
                    } else if line.contains("deleted=1") {
                        listed.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }));
                let purged = if with_identity {
                    provider
                        .delete_permanent_with_identity(path, identity.as_deref())
                        .await
                } else {
                    provider.delete_permanent(path).await
                };
                assert!(
                    matches!(purged, Err(ProviderError::Other(ref m)) if m.contains("no longer in the Dosya trash")),
                    "folder {folder}, identity {with_identity}: {purged:?}"
                );
                let fs = state.lock().unwrap();
                assert!(
                    !purge_sent(&fs.log),
                    "folder {folder}, identity {with_identity}: {:?}",
                    fs.log
                );
                assert!(
                    fs.files.iter().any(|f| f.id == id) || fs.folders.iter().any(|f| f.id == id)
                );
            }
        }
    }

    /// Gral G6: a key the server repeats in its message is redacted, in a
    /// JSON reply and in plain text, also where the shared scrub cuts the
    /// text short.
    #[test]
    fn an_api_key_in_an_error_reply_is_redacted() {
        let key = "dos_EXAMPLE01234567890123456789";
        let long = format!("{} {key} tail", "x".repeat(190));
        for body in [
            format!(r#"{{"ok":false,"error":"invalid {key}"}}"#),
            format!("invalid key {key}"),
            format!(r#"{{"ok":false,"error":"{long}"}}"#),
            long.clone(),
        ] {
            let shown = DosyaProvider::classify(401, &body, "x").to_string();
            assert!(!shown.contains("EXAMPLE0123"), "{shown}");
        }
        assert_eq!(redact_api_keys("a dos_k-1_x, b"), "a dos_[redacted], b");
    }

    /// Gral G8: the kind of a 400 without a code does not depend on the
    /// language of the message.
    #[test]
    fn a_400_without_a_code_is_classified_alike_in_every_language() {
        let kind = |text: &str| {
            std::mem::discriminant(&DosyaProvider::classify(
                400,
                &format!(r#"{{"ok":false,"error":"{text}"}}"#),
                "x",
            ))
        };
        assert_eq!(
            kind("File exceeds the 2 GB size limit for this workspace"),
            kind("Il file supera il limite di 2 GB per questo workspace")
        );
    }

    /// D7: a transfer worker shares the path cache of its session, so what
    /// the session forgets the worker does not keep.
    #[tokio::test]
    async fn a_worker_forgets_what_its_session_forgot() {
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        add_file(&state, "f.txt", Some(&a), b"f");
        assert_eq!(provider.list("/a").await.unwrap().len(), 1);
        let mut worker = provider.clone_worker();
        provider.rename("/a", "/b").await.unwrap();
        provider.mkdir("/a").await.unwrap();
        assert!(
            worker.list("/a").await.unwrap().is_empty(),
            "the worker lists the new /a, not the folder now at /b"
        );
    }

    /// D8: a purge from a trash list read before another client restored
    /// the item is refused, and the live item stays.
    #[tokio::test]
    async fn a_purge_from_a_stale_trash_list_never_purges_a_restored_item() {
        let (state, mut provider) = connected().await;
        let file = add_file(&state, "a.txt", None, b"a");
        let folder = add_folder(&state, "docs", None);
        provider.delete("/a.txt").await.unwrap();
        provider.rmdir_recursive("/docs").await.unwrap();
        assert_eq!(provider.list_trash().await.unwrap().len(), 2);
        {
            let mut fs = state.lock().unwrap();
            fs.files[0].deleted = false;
            fs.folders[0].deleted = false;
        }
        for (id, is_folder) in [(file.as_str(), false), (folder.as_str(), true)] {
            assert!(
                matches!(
                    provider.permanently_delete_trash(id, is_folder).await,
                    Err(ProviderError::Other(ref m)) if m.contains("no longer in the Dosya trash")
                ),
                "{id}"
            );
        }
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert_eq!(fs.folders.len(), 1);
        assert!(!purge_sent(&fs.log), "{:?}", fs.log);
    }

    /// An item restored by another client after its last check, or between
    /// two passes of a folder purge, survives the purge where it was put.
    #[tokio::test]
    async fn an_item_restored_as_its_purge_arrives_is_kept() {
        for (folder, passes) in [(false, 0u32), (true, 0), (true, 1)] {
            let (state, mut provider) = connected().await;
            let id = if folder {
                let id = add_folder(&state, "docs", None);
                provider.rmdir_recursive("/docs").await.unwrap();
                id
            } else {
                let id = add_file(&state, "a.txt", None, b"a");
                provider.delete("/a.txt").await.unwrap();
                id
            };
            let purge = format!(
                "DELETE /api/{}/{id}",
                if folder { "folders" } else { "files" }
            );
            {
                let mut fs = state.lock().unwrap();
                fs.purge_passes = passes;
                let (at, restored) = (purge.clone(), id.clone());
                fs.on_request = Some(Arc::new(move |line, fs| {
                    if line.starts_with(&at) && fs.purge_passes == 0 {
                        for f in fs.files.iter_mut().filter(|f| f.id == restored) {
                            f.deleted = false;
                        }
                        for f in fs.folders.iter_mut().filter(|f| f.id == restored) {
                            f.deleted = false;
                        }
                    }
                }));
            }
            let purged = provider.permanently_delete_trash(&id, folder).await;
            assert!(
                matches!(purged, Err(ProviderError::Other(ref m)) if m.contains("no longer in the Dosya trash")),
                "{purge}, {passes}: {purged:?}"
            );
            let fs = state.lock().unwrap();
            assert!(
                fs.files.iter().any(|f| f.id == id && !f.deleted)
                    || fs.folders.iter().any(|f| f.id == id && !f.deleted),
                "{purge}, {passes}: not where it was restored"
            );
            let sent = fs.log.iter().filter(|l| **l == purge).count();
            assert_eq!(sent as u32, passes + 1, "{:?}", fs.log);
        }
    }

    /// The answer to the purge itself is lost: the item is deleted, or was
    /// restored meanwhile and is in the trash again with nothing to put it
    /// back. The error sends to both places, and the purge is not sent again:
    /// a second one would delete the restored item.
    #[tokio::test]
    async fn a_purge_whose_answer_is_lost_says_to_look_in_both_places() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for answer in [
            "",
            "HTTP/1.1 200 OK\r\ncontent-length: 20\r\nconnection: close\r\n\r\n{\"ok\":",
            "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\noops",
            "HTTP/1.1 502 Bad Gateway\r\ncontent-length: 4\r\nconnection: close\r\n\r\noops",
        ] {
            let (_state, mut provider) = connected().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            provider.api_base = format!("http://{}/api", listener.local_addr().unwrap());
            let requests = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&requests);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut request = [0u8; 4096];
                    if socket.read(&mut request).await.unwrap_or(0) > 0 {
                        seen.fetch_add(1, Ordering::SeqCst);
                        socket.write_all(answer.as_bytes()).await.ok();
                    }
                }
            });
            let error = provider
                .purge_if_trashed("file_1", false)
                .await
                .unwrap_err();
            assert!(crate::providers::was_applied(&error), "{answer:?}: {error}");
            assert!(
                error.to_string().contains("so look in both"),
                "{answer:?}: {error}"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{answer:?}");
        }
    }

    /// The same when the item is not put back for sure. A refusal says it is
    /// in the trash; a lost answer, of a restore that was applied or not,
    /// does not claim to know and says to look in both places.
    #[tokio::test]
    async fn a_restored_item_trashed_again_by_its_purge_is_reported() {
        for case in ["refused", "lost", "applied and lost"] {
            let (state, mut provider) = connected().await;
            let id = add_file(&state, "a.txt", None, b"a");
            provider.delete("/a.txt").await.unwrap();
            let (purge, back) = (
                format!("DELETE /api/files/{id}"),
                format!("PUT /api/files/{id}"),
            );
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                if line == purge {
                    fs.files[0].deleted = false;
                } else if line == back && case == "refused" {
                    let mut other = fs.files[0].clone();
                    other.id = "file_other".into();
                    other.deleted = false;
                    fs.files.push(other);
                } else if line == back {
                    fs.files[0].deleted = case == "lost";
                    fs.unavailable = 1;
                }
            }));
            let said = provider
                .permanently_delete_trash(&id, false)
                .await
                .unwrap_err()
                .to_string();
            assert!(said.contains("was not purged"), "{case}: {said}");
            let refused = case == "refused";
            assert_eq!(
                said.contains("is in the Dosya trash again and could not be put back"),
                refused,
                "{case}: {said}"
            );
            assert_eq!(
                said.contains("back in its place or still in the Dosya trash, so look in both"),
                !refused,
                "{case}: {said}"
            );
            let fs = state.lock().unwrap();
            let file = fs.files.iter().find(|f| f.id == id).unwrap();
            assert_eq!(file.deleted, case != "applied and lost", "{case}");
        }
    }

    /// A restore whose connection ends without an answer, or with one that
    /// cannot be read, may have been applied, and is sent once.
    #[tokio::test]
    async fn a_restore_without_an_answer_is_unconfirmed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for answer in [
            "",
            "HTTP/1.1 200 OK\r\ncontent-length: 20\r\nconnection: close\r\n\r\n{\"ok\":",
            "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\noops",
        ] {
            let (_state, mut provider) = connected().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            provider.api_base = format!("http://{}/api", listener.local_addr().unwrap());
            let requests = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&requests);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut request = [0u8; 4096];
                    if socket.read(&mut request).await.unwrap_or(0) > 0 {
                        seen.fetch_add(1, Ordering::SeqCst);
                        socket.write_all(answer.as_bytes()).await.ok();
                    }
                }
            });
            let error = provider
                .restore_from_trash("file_1", false)
                .await
                .unwrap_err();
            assert!(crate::providers::was_applied(&error), "{answer:?}: {error}");
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{answer:?}");
        }
    }

    /// Gral R5: only an answer that says the item is not deleted reads as a
    /// restore; one that does not say either way is reported as unknown.
    /// Both purge nothing.
    #[test]
    fn the_trash_state_of_an_answer_is_read_only_from_what_it_says() {
        use serde_json::json;
        let state = |v: serde_json::Value| trash_state(Some(&v));
        assert_eq!(
            state(json!({ "deleted_at": 1_700_000_000 })),
            TrashState::Trashed
        );
        assert_eq!(
            state(json!({ "deleted_at": "2026-12-21T03:00:00Z" })),
            TrashState::Trashed
        );
        assert_eq!(
            state(json!({ "is_deleted": 1, "deleted_at": null })),
            TrashState::Trashed
        );
        assert_eq!(state(json!({ "deleted_at": null })), TrashState::Live);
        assert_eq!(state(json!({ "is_deleted": false })), TrashState::Live);
        assert_eq!(
            state(json!({ "id": "file_x", "name": "a.txt" })),
            TrashState::Unknown
        );
        // A word the parser does not know is not a deletion, and a false
        // flag written as a string is false.
        assert_eq!(
            state(json!({ "deleted_at": null, "is_deleted": "false" })),
            TrashState::Live
        );
        assert_eq!(
            state(json!({ "deleted_at": "unknown" })),
            TrashState::Unknown
        );
        assert_eq!(state(json!({ "is_deleted": "yes" })), TrashState::Unknown);
        assert_eq!(
            state(json!({ "deleted_at": 1_700_000_000, "is_deleted": "maybe" })),
            TrashState::Unknown
        );
        assert_eq!(state(json!({ "is_deleted": "1" })), TrashState::Trashed);
        assert_eq!(state(json!("file_x")), TrashState::Unknown);
        assert_eq!(trash_state(None), TrashState::Unknown);
    }

    /// Gral R5: a purge whose state check gets an answer that does not say
    /// whether the item is deleted purges nothing and says the state is
    /// unknown, not that the item was restored.
    #[tokio::test]
    async fn an_answer_that_does_not_say_is_not_reported_as_a_restore() {
        let (state, mut provider) = connected().await;
        let file = add_file(&state, "a.txt", None, b"a");
        let folder = add_folder(&state, "docs", None);
        provider.delete("/a.txt").await.unwrap();
        provider.rmdir_recursive("/docs").await.unwrap();
        state.lock().unwrap().bare_item_state = true;
        for (id, is_folder) in [(file.as_str(), false), (folder.as_str(), true)] {
            let message = provider
                .permanently_delete_trash(id, is_folder)
                .await
                .unwrap_err()
                .to_string();
            assert!(!message.contains("restored"), "{message}");
            assert!(message.contains("does not say"), "{message}");
        }
        let fs = state.lock().unwrap();
        assert!(!purge_sent(&fs.log), "{:?}", fs.log);
    }

    /// D9: a restore is a write: a 5xx is not answered by sending it again.
    #[tokio::test]
    async fn a_503_on_a_restore_is_not_sent_again() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"a");
        provider.delete("/a.txt").await.unwrap();
        state.lock().unwrap().unavailable = 1;
        assert!(provider.restore_from_trash(&id, false).await.is_err());
        let restores = log_of(&state)
            .iter()
            .filter(|l| **l == format!("PUT /api/files/{id}"))
            .count();
        assert_eq!(restores, 1);
    }

    /// D9: plain http to a loopback host is a test build's only.
    #[test]
    fn a_grant_over_plain_http_is_refused_outside_the_tests() {
        let url = |u: &str| reqwest::Url::parse(u).unwrap();
        assert!(!grant_scheme_allowed(
            &url("http://127.0.0.1:9/r2/x"),
            false
        ));
        assert!(!grant_scheme_allowed(&url("http://localhost/r2/x"), false));
        assert!(grant_scheme_allowed(&url("http://127.0.0.1:9/r2/x"), true));
        assert!(!grant_scheme_allowed(&url("http://example.com/x"), true));
        assert!(grant_scheme_allowed(&url("https://r2.example/x"), false));
    }

    /// The same rule through a download, with the provider as the app builds
    /// it: the grant is refused before the storage hears anything.
    #[tokio::test]
    async fn a_download_granted_over_plain_http_is_never_fetched() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        provider.loopback_grants = DosyaProvider::new(DosyaConfig {
            api_key: SecretString::from("dos_test".to_string()),
            workspace_id: None,
            initial_path: None,
        })
        .loopback_grants;
        let refused = provider.download_to_bytes("/a.txt").await;
        assert!(
            matches!(refused, Err(ProviderError::ServerError(ref m)) if m.contains("non-https address")),
            "{refused:?}"
        );
        assert_eq!(state.lock().unwrap().storage_hits, 0);
    }

    /// D9: a quota refusal is read from the machine code, not from words.
    #[test]
    fn a_quota_refusal_is_read_from_its_code_not_from_words() {
        let c = DosyaProvider::classify;
        for body in [
            r#"{"ok":false,"error":"Workspace storage is full","code":"quota"}"#,
            r#"{"ok":false,"error":"Workspace storage is full","error_code":"quota"}"#,
            r#"{"ok":false,"error":"quota"}"#,
        ] {
            assert!(
                matches!(c(400, body, "x"), ProviderError::QuotaExceeded(_)),
                "{body}"
            );
        }
        for body in [
            r#"{"ok":false,"error":"Not enough storage left"}"#,
            r#"{"ok":false,"error":"Unknown storage region"}"#,
        ] {
            assert!(
                matches!(c(400, body, "x"), ProviderError::Other(ref m) if m.contains("storage")),
                "{body}"
            );
        }
        assert!(matches!(
            c(
                400,
                r#"{"ok":false,"error":"busy","code":"concurrent_upload_limit"}"#,
                "x"
            ),
            ProviderError::ServerError(_)
        ));
    }

    // ─── Review Bam, 2026-12-22 ───

    fn sent(state: &Shared, prefix: &str) -> usize {
        log_of(state)
            .iter()
            .filter(|l| l.starts_with(prefix))
            .count()
    }

    /// Bam D1: a source rewritten at the same size between two parts is
    /// refused before `complete`, so no mixed version is stored.
    #[tokio::test]
    async fn a_source_changed_during_a_multipart_upload_is_never_completed() {
        let (state, mut provider) = connected().await;
        let local = temp_with(&[1u8; 2_300]);
        let path = local.path().to_path_buf();
        state.lock().unwrap().on_request = Some(Arc::new(move |line, _fs| {
            if line.ends_with("/part/6") {
                std::fs::write(&path, [2u8; 2_300]).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
                    .unwrap();
            }
        }));
        assert!(provider
            .upload(local.path().to_str().unwrap(), "/large.bin", None)
            .await
            .is_err());
        let log = log_of(&state);
        assert!(!log.iter().any(|l| l.ends_with("/complete")), "{log:?}");
        assert_eq!(sent(&state, "DELETE /api/upload/"), 1, "{log:?}");
        assert!(state.lock().unwrap().files.is_empty());
    }

    /// Another file put at the path between two parts and taken away before
    /// the last check gives none of its bytes: every part is read from the
    /// file opened first.
    #[tokio::test]
    async fn a_source_swapped_and_put_back_gives_no_bytes_of_the_other_file() {
        let (state, mut provider) = connected().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.bin");
        let aside = dir.path().join("aside.bin");
        std::fs::write(&path, [1u8; 2_300]).unwrap();
        let (at, kept) = (path.clone(), aside.clone());
        state.lock().unwrap().on_request = Some(Arc::new(move |line, _fs| {
            if line.ends_with("/part/1") {
                std::fs::rename(&at, &kept).unwrap();
                std::fs::write(&at, [2u8; 2_300]).unwrap();
            } else if line.ends_with("/part/6") {
                std::fs::remove_file(&at).unwrap();
                std::fs::rename(&kept, &at).unwrap();
            }
        }));
        provider
            .upload(path.to_str().unwrap(), "/large.bin", None)
            .await
            .unwrap();
        assert!(!aside.exists(), "the file was swapped and put back");
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert!(
            fs.files[0].data.iter().all(|b| *b == 1),
            "bytes of the other file were uploaded"
        );
    }

    /// Bam D2: an overwriting copy whose last rename fails puts the old file
    /// back and leaves no temporary copy.
    #[tokio::test]
    async fn a_server_copy_whose_last_rename_fails_restores_the_old_file() {
        let (state, mut provider) = connected().await;
        add_file(&state, "src.txt", None, b"new");
        let old = add_file(&state, "dst.txt", None, b"old");
        state.lock().unwrap().on_request = Some(Arc::new(|line, fs| {
            if line.ends_with("/rename") {
                fs.unavailable = 1;
            }
        }));
        let err = provider
            .server_copy("/src.txt", "/dst.txt")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("in its place"), "{err}");
        let fs = state.lock().unwrap();
        let mut live: Vec<_> = fs
            .files
            .iter()
            .filter(|f| !f.deleted)
            .map(|f| f.name.as_str())
            .collect();
        live.sort_unstable();
        assert_eq!(live, ["dst.txt", "src.txt"]);
        assert!(fs.files.iter().any(|f| f.id == old && !f.deleted));
    }

    /// The file at the destination, moved elsewhere while the copy was being
    /// made, is not the one to replace any more: it is not trashed where it
    /// is now, and the copy takes the free name.
    #[tokio::test]
    async fn a_server_copy_does_not_trash_a_file_moved_meanwhile() {
        for taken_again in [false, true] {
            let (state, mut provider) = connected().await;
            add_file(&state, "src.txt", None, b"new");
            let old = add_file(&state, "dst.txt", None, b"old");
            let away = add_folder(&state, "away", None);
            let (moved, to) = (old.clone(), away.clone());
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                if line.ends_with("/copy") {
                    let i = fs.live_file(&moved).unwrap();
                    fs.files[i].folder = Some(to.clone());
                    if taken_again {
                        let mut other = fs.files[i].clone();
                        other.id = "file_other".into();
                        other.folder = None;
                        other.data = b"someone else's".to_vec();
                        fs.files.push(other);
                    }
                }
            }));
            let copied = provider.server_copy("/src.txt", "/dst.txt").await;
            assert_eq!(copied.is_ok(), !taken_again, "{copied:?}");
            let fs = state.lock().unwrap();
            let kept = fs.files.iter().find(|f| f.id == old).unwrap();
            assert!(!kept.deleted, "the moved file was trashed");
            assert_eq!(kept.folder.as_deref(), Some(away.as_str()));
            let live: Vec<_> = fs
                .files
                .iter()
                .filter(|f| !f.deleted && f.folder.is_none() && f.name != "src.txt")
                .map(|f| (f.name.as_str(), f.data.as_slice()))
                .collect();
            let expected: &[u8] = if taken_again {
                b"someone else's"
            } else {
                b"new"
            };
            assert_eq!(live, [("dst.txt", expected)]);
        }
    }

    /// The destination folder moved, and made again, while the copy was being
    /// written in it: nothing is replaced in the folder that moved, and the
    /// copy does not stay there, on a taken name and on a free one.
    #[tokio::test]
    async fn a_server_copy_does_not_follow_a_folder_moved_meanwhile() {
        for taken in [true, false] {
            let (state, mut provider) = connected().await;
            add_file(&state, "src.txt", None, b"new");
            let a = add_folder(&state, "a", None);
            if taken {
                add_file(&state, "dst.txt", Some(&a), b"old");
            }
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                if line.ends_with("/copy") {
                    fs.folders.iter_mut().find(|f| f.id == a).unwrap().name = "b".into();
                    fs.folders.push(Folder {
                        id: "fld_again".into(),
                        name: "a".into(),
                        parent: None,
                        deleted: false,
                    });
                }
            }));
            let said = provider
                .server_copy("/src.txt", "/a/dst.txt")
                .await
                .unwrap_err()
                .to_string();
            assert!(said.contains("'/a' was moved or replaced"), "{said}");
            let fs = state.lock().unwrap();
            let mut live: Vec<_> = fs
                .files
                .iter()
                .filter(|f| !f.deleted)
                .map(|f| (f.name.as_str(), f.data.as_slice()))
                .collect();
            live.sort_unstable();
            let mut expected: Vec<(&str, &[u8])> = vec![("src.txt", b"new".as_slice())];
            if taken {
                expected.insert(0, ("dst.txt", b"old".as_slice()));
            }
            assert_eq!(live, expected, "taken: {taken}");
        }
    }

    /// The destination folder moved, and made again, between the trash of the
    /// old file and the name of the copy: the copy is not reported as done.
    /// The error says where the new file and the old one are; a copy that
    /// replaced nothing is taken back.
    #[tokio::test]
    async fn a_server_copy_whose_folder_moved_during_the_swap_is_not_a_success() {
        for replaces in [true, false] {
            let (state, mut provider) = connected().await;
            add_file(&state, "src.txt", None, b"new");
            let a = add_folder(&state, "a", None);
            let old = add_file(&state, "copy notes.txt", Some(&a), b"old");
            let (folder, moved) = (a.clone(), old.clone());
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                if line.ends_with("/copy") && !replaces {
                    let i = fs.live_file(&moved).unwrap();
                    fs.files[i].folder = None;
                } else if line.ends_with("/rename") {
                    let there = fs.folders.iter_mut().find(|f| f.id == folder);
                    there.unwrap().name = "b".into();
                    fs.folders.push(Folder {
                        id: "fld_again".into(),
                        name: "a".into(),
                        parent: None,
                        deleted: false,
                    });
                }
            }));
            let error = provider
                .server_copy("/src.txt", "/a/copy notes.txt")
                .await
                .unwrap_err();
            // "copy not" is one of the words of a server that does not copy:
            // in a name, it must not send the file again another way.
            assert!(!crate::copy_fallback::should_attempt_copy_fallback(&error));
            let said = error.to_string();
            assert!(said.contains("'/a' was moved or replaced"), "{said}");
            assert_eq!(
                said.contains(
                    "not at '/a/copy notes.txt', and the one it replaced is in the Dosya trash"
                ),
                replaces,
                "{said}"
            );
            let fs = state.lock().unwrap();
            let kept = fs.files.iter().find(|f| f.id == old).unwrap();
            assert_eq!(kept.deleted, replaces);
            let copies: Vec<_> = fs
                .files
                .iter()
                .filter(|f| f.folder.as_deref() == Some(a.as_str()) && f.id != old)
                .map(|f| (f.name.as_str(), f.deleted))
                .collect();
            assert_eq!(copies, [("copy notes.txt", !replaces)]);
        }
    }

    /// A finished copy whose folder cannot be read again may be in its place:
    /// it is kept, the error says to look, and the file is not sent again by
    /// download and upload, though its name holds "copy not", the words of a
    /// server that does not copy.
    #[tokio::test]
    async fn a_server_copy_whose_folder_cannot_be_read_again_is_unconfirmed() {
        for (taken, last_write) in [(false, "/copy"), (true, "/rename")] {
            let (state, mut provider) = connected().await;
            add_file(&state, "src.txt", None, b"new");
            let a = add_folder(&state, "a", None);
            if taken {
                add_file(&state, "copy notes.txt", Some(&a), b"old");
            }
            let written = std::sync::atomic::AtomicBool::new(false);
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                use std::sync::atomic::Ordering;
                // The folder read after the last write, and its three retries.
                if written.swap(false, Ordering::SeqCst) {
                    fs.unavailable = 4;
                }
                if line.ends_with(last_write) {
                    written.store(true, Ordering::SeqCst);
                }
            }));
            let error = crate::copy_fallback::server_side_copy_with_fallback(
                &mut provider,
                "/src.txt",
                "/a/copy notes.txt",
            )
            .await
            .unwrap_err();
            assert!(matches!(error, ProviderError::PartialCopy(_)), "{error:?}");
            let said = error.to_string();
            assert!(said.contains("could not be read again"), "{said}");
            let fs = state.lock().unwrap();
            assert!(
                !fs.log
                    .iter()
                    .any(|l| l.contains("/download") || l.contains("/upload")),
                "{:?}",
                fs.log
            );
            let live: Vec<_> = fs
                .files
                .iter()
                .filter(|f| f.folder.as_deref() == Some(a.as_str()) && !f.deleted)
                .map(|f| (f.name.as_str(), f.data.as_slice()))
                .collect();
            assert_eq!(live, [("copy notes.txt", b"new".as_slice())]);
        }
    }

    /// A copy whose answer is lost, cut short, not Dosya's or a server error
    /// may have been made: it is sent once, by no other way, and the error
    /// gives the name to look for.
    #[tokio::test]
    async fn a_server_copy_without_a_readable_answer_is_unconfirmed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for answer in [
            "",
            "HTTP/1.1 201 Created\r\ncontent-length: 20\r\nconnection: close\r\n\r\n{\"ok\":",
            "HTTP/1.1 201 Created\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}",
            "HTTP/1.1 502 Bad Gateway\r\ncontent-length: 12\r\nconnection: close\r\n\r\nnot allowed.",
        ] {
            let (_state, mut provider) = connected().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            provider.api_base = format!("http://{}/api", listener.local_addr().unwrap());
            let requests = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&requests);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut request = [0u8; 4096];
                    if socket.read(&mut request).await.unwrap_or(0) > 0 {
                        seen.fetch_add(1, Ordering::SeqCst);
                        socket.write_all(answer.as_bytes()).await.ok();
                    }
                }
            });
            let error = provider
                .copy_file_id("file_1", None, "b.txt.aeroftp-copy-1", "/copy notes.txt")
                .await
                .unwrap_err();
            assert!(
                matches!(error, ProviderError::PartialCopy(_)),
                "{answer:?}: {error:?}"
            );
            let said = error.to_string();
            assert!(said.contains("as 'b.txt.aeroftp-copy-1'"), "{said}");
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{answer:?}");
        }
    }

    /// A refused copy wrote nothing: its error stays the refusal.
    #[tokio::test]
    async fn a_refused_server_copy_is_not_a_partial_copy() {
        let (_state, provider) = connected().await;
        let error = provider
            .copy_file_id("file_gone", None, "b.txt", "/b.txt")
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)), "{error:?}");
    }

    /// A copy that cannot take its name nor be taken back is named by its id.
    #[tokio::test]
    async fn a_copy_left_without_its_name_is_a_partial_copy() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        {
            let mut fs = state.lock().unwrap();
            fs.copy_ignores_name = true;
            fs.on_request = Some(Arc::new(|line, fs| {
                if line.ends_with("/rename") {
                    fs.unavailable = u32::MAX;
                }
            }));
        }
        let error = provider.server_copy("/a.txt", "/b.txt").await.unwrap_err();
        assert!(matches!(error, ProviderError::PartialCopy(_)), "{error:?}");
        let fs = state.lock().unwrap();
        let copy = fs.files.iter().find(|f| f.name == "Copy of a.txt").unwrap();
        let said = error.to_string();
        assert!(said.contains(&format!("(id {})", copy.id)), "{said}");
    }

    /// A Stop pressed while the copy still looks its paths up writes nothing.
    #[tokio::test]
    async fn a_stop_during_the_lookups_of_a_server_copy_copies_nothing() {
        use crate::providers::copy_stop::{fixture::Seen, stoppable};
        let (state, mut provider) = connected().await;
        add_file(&state, "src.txt", None, b"new");
        let seen = Arc::new(Seen::default());
        let stop = Arc::clone(&seen);
        state.lock().unwrap().on_request = Some(Arc::new(move |line, _fs| {
            if line.starts_with("GET /api/files?") {
                stop.press_stop();
            }
        }));
        let copied = stoppable(seen.as_ref(), provider.server_copy("/src.txt", "/dst.txt")).await;
        assert!(
            matches!(copied, Err(ProviderError::Cancelled)),
            "{copied:?}"
        );
        assert_eq!(sent(&state, "POST "), 0, "{:?}", log_of(&state));
        assert_eq!(state.lock().unwrap().files.len(), 1);
    }

    /// A Stop pressed while an overwriting copy swaps the two files does not
    /// cut the swap: a refused trash or rename is sent again, and the new
    /// file is under the name.
    #[tokio::test]
    async fn a_stop_during_the_swap_of_a_server_copy_still_ends_it() {
        use crate::providers::copy_stop::{fixture::Seen, stoppable};
        for step in ["trash", "rename"] {
            let (state, mut provider) = connected().await;
            add_file(&state, "src.txt", None, b"new");
            let old = add_file(&state, "dst.txt", None, b"old");
            let seen = Arc::new(Seen::default());
            let (stop, trash) = (Arc::clone(&seen), format!("DELETE /api/files/{old}"));
            let pressed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let press = Arc::clone(&pressed);
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                let hit = match step {
                    "trash" => line.starts_with(&trash),
                    _ => line.ends_with("/rename"),
                };
                if hit && !press.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    stop.press_stop();
                    fs.throttle = 1;
                }
            }));
            stoppable(seen.as_ref(), provider.server_copy("/src.txt", "/dst.txt"))
                .await
                .unwrap_or_else(|e| panic!("{step}: {e}"));
            assert!(
                pressed.load(std::sync::atomic::Ordering::SeqCst),
                "{step}: Stop was never pressed"
            );
            let fs = state.lock().unwrap();
            let live: Vec<_> = fs.files.iter().filter(|f| !f.deleted).collect();
            assert_eq!(live.len(), 2, "{step}");
            let named = live.iter().find(|f| f.name == "dst.txt").expect(step);
            assert_ne!(named.id, old, "{step}");
        }
    }

    /// Bam D2: when the old file cannot be restored either, the error names
    /// it and the copy.
    #[tokio::test]
    async fn a_server_copy_that_cannot_be_undone_names_what_it_left() {
        let (state, mut provider) = connected().await;
        add_file(&state, "src.txt", None, b"new");
        let old = add_file(&state, "dst.txt", None, b"old");
        let restore = format!("PUT /api/files/{old}");
        state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
            if line.ends_with("/rename") || line == restore {
                fs.unavailable = 1;
            }
        }));
        let said = provider
            .server_copy("/src.txt", "/dst.txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(said.contains(&format!("(id {old})")), "{said}");
        assert!(said.contains("/dst.txt.aeroftp-copy-"), "{said}");
    }

    /// Bam D17: when the folder cannot be read either, the error does not
    /// claim to know which of the two names the new copy has.
    #[tokio::test]
    async fn a_server_copy_that_cannot_look_says_it_does_not_know() {
        let (state, mut provider) = connected().await;
        add_file(&state, "src.txt", None, b"new");
        let old = add_file(&state, "dst.txt", None, b"old");
        let down = std::sync::atomic::AtomicBool::new(false);
        state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
            use std::sync::atomic::Ordering;
            if line.ends_with("/rename") {
                down.store(true, Ordering::SeqCst);
            }
            if down.load(Ordering::SeqCst) {
                fs.unavailable = 1;
            }
        }));
        let said = provider
            .server_copy("/src.txt", "/dst.txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(said.contains("could not be read"), "{said}");
        assert!(said.contains(&format!("(id {old})")), "{said}");
        assert!(
            said.contains("'/dst.txt' or at '/dst.txt.aeroftp-copy-"),
            "{said}"
        );
    }

    #[test]
    fn the_temporary_name_of_a_copy_stays_within_the_limit() {
        for name in ["a.txt".to_string(), "\u{e9}".repeat(FILE_NAME_MAX_CHARS)] {
            let temp = temp_copy_name(&name);
            assert_eq!(name_refusal(&temp, false), None, "{temp}");
            assert!(temp.contains(".aeroftp-copy-"));
        }
    }

    /// Bam D4: a file and a folder of one name are never told apart by a
    /// guess, while the folder still leads to what it holds.
    #[tokio::test]
    async fn a_file_and_a_folder_of_one_name_are_refused_as_ambiguous() {
        let (state, mut provider) = connected().await;
        let x = add_folder(&state, "x", None);
        add_file(&state, "x", None, b"file");
        add_file(&state, "in.txt", Some(&x), b"inside");
        for refused in [
            provider.delete("/x").await,
            provider.rmdir_recursive("/x").await,
            provider.rename("/x", "/y").await,
            provider.delete_permanent("/x").await.map(|_| ()),
        ] {
            let said = refused.unwrap_err().to_string();
            assert!(said.contains("both a file and a folder"), "{said}");
        }
        assert_eq!(sent(&state, "DELETE ") + sent(&state, "PUT "), 0);
        assert_eq!(provider.list("/x").await.unwrap().len(), 1);
        assert_eq!(provider.stat("/x/in.txt").await.unwrap().size, 6);
    }

    /// Bam D5: with `/docs` cached, then deleted and made again by another
    /// client, a lookup under it finds the new folder.
    #[tokio::test]
    async fn a_miss_under_a_cached_folder_is_looked_up_again() {
        let (state, mut provider) = connected().await;
        for remade in 0..4 {
            let docs = add_folder(&state, "docs", None);
            provider.paths.clear();
            provider.list("/docs").await.unwrap();
            state.lock().unwrap().folders.retain(|f| f.id != docs);
            let docs = add_folder(&state, "docs", None);
            add_file(&state, "a.txt", Some(&docs), b"new");
            match remade {
                0 => assert_eq!(provider.stat("/docs/a.txt").await.unwrap().size, 3),
                1 => assert!(provider.exists("/docs/a.txt").await.unwrap()),
                2 => assert_eq!(
                    provider.download_to_bytes("/docs/a.txt").await.unwrap(),
                    b"new"
                ),
                _ => assert_eq!(
                    provider.read_range("/docs/a.txt", 0, 2).await.unwrap(),
                    b"ne"
                ),
            }
            state.lock().unwrap().folders.clear();
        }
    }

    /// With `/a/docs` cached, `/a` moved to `/b` by another client and made
    /// again with a file of the same name, a read of the path gives the file
    /// there now, whether the listing says where its folder is or not.
    #[tokio::test]
    async fn a_read_gives_the_file_at_the_path_not_the_one_of_a_moved_folder() {
        for no_breadcrumbs in [false, true] {
            for read in 0..4 {
                let (state, mut provider) = connected().await;
                state.lock().unwrap().no_breadcrumbs = no_breadcrumbs;
                let a = add_folder(&state, "a", None);
                let docs = add_folder(&state, "docs", Some(&a));
                add_file(&state, "x.txt", Some(&docs), b"old");
                add_file(&state, "only-old.txt", Some(&docs), b"old");
                provider.list("/a/docs").await.unwrap();
                assert_eq!(
                    provider.paths.get("/a/docs").as_deref(),
                    Some(docs.as_str()),
                    "/a/docs must be cached before it moves"
                );
                moved_away(&state, &a, "b");
                let new_a = add_folder(&state, "a", None);
                let new_docs = add_folder(&state, "docs", Some(&new_a));
                add_file(&state, "x.txt", Some(&new_docs), b"brand new");
                let case = format!("read {read}, without breadcrumbs {no_breadcrumbs}");
                match read {
                    0 => {
                        let listed = provider.list("/a/docs").await.unwrap();
                        let rows: Vec<_> =
                            listed.iter().map(|e| (e.name.as_str(), e.size)).collect();
                        assert_eq!(rows, [("x.txt", 9)], "{case}");
                    }
                    1 => assert_eq!(
                        provider.stat("/a/docs/x.txt").await.unwrap().size,
                        9,
                        "{case}"
                    ),
                    2 => assert_eq!(
                        provider.download_to_bytes("/a/docs/x.txt").await.unwrap(),
                        b"brand new",
                        "{case}"
                    ),
                    _ => assert_eq!(
                        provider.read_range("/a/docs/x.txt", 0, 5).await.unwrap(),
                        b"brand",
                        "{case}"
                    ),
                }
                assert_eq!(
                    provider.paths.get("/a/docs").as_deref(),
                    Some(new_docs.as_str()),
                    "{case}: the cache still names the folder that moved"
                );
            }
        }
    }

    /// A folder moved away with nothing in its place: its old path is not
    /// there, and its files are not read through it.
    #[tokio::test]
    async fn the_old_path_of_a_moved_folder_is_not_there() {
        for no_breadcrumbs in [false, true] {
            let (state, mut provider) = connected().await;
            state.lock().unwrap().no_breadcrumbs = no_breadcrumbs;
            let a = add_folder(&state, "a", None);
            add_file(&state, "x.txt", Some(&a), b"old");
            for path in ["/a", "/a/x.txt"] {
                provider.paths.insert("/a".into(), a.clone());
                if path == "/a" {
                    moved_away(&state, &a, "b");
                }
                let read = if path == "/a" {
                    provider.list(path).await.map(|_| ())
                } else {
                    provider.download_to_bytes(path).await.map(|_| ())
                };
                assert!(
                    matches!(read, Err(ProviderError::NotFound(_))),
                    "{path}: {read:?}"
                );
            }
            assert_eq!(
                provider.download_to_bytes("/b/x.txt").await.unwrap(),
                b"old"
            );
        }
    }

    /// The check of the path costs nothing when the cached folder is where it
    /// was: one listing per read, as before.
    #[tokio::test]
    async fn a_read_under_a_cached_folder_asks_for_one_listing() {
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        let docs = add_folder(&state, "docs", Some(&a));
        add_file(&state, "x.txt", Some(&docs), b"x");
        provider.list("/a/docs").await.unwrap();
        let before = sent(&state, "GET /api/");
        provider.stat("/a/docs/x.txt").await.unwrap();
        provider.list("/a/docs").await.unwrap();
        assert_eq!(
            sent(&state, "GET /api/"),
            before + 2,
            "{:?}",
            log_of(&state)
        );
    }

    /// Bam D5: a miss that no cached folder can explain is asked once.
    #[tokio::test]
    async fn a_plain_miss_is_not_looked_up_twice() {
        let (state, mut provider) = connected().await;
        assert!(!provider.exists("/nope.txt").await.unwrap());
        assert!(!provider.exists("/nodir/nope.txt").await.unwrap());
        assert_eq!(sent(&state, "GET /api/files?"), 2, "{:?}", log_of(&state));
    }

    /// Bam D6: a glob the server search cannot answer walks the listings.
    #[tokio::test]
    async fn find_walks_for_a_glob_the_search_cannot_answer() {
        let (state, mut provider) = connected().await;
        for name in ["a.jpg", "b.png", "c.txt", "ext:md"] {
            add_file(&state, name, None, b"1");
        }
        for (pattern, expected) in [
            ("*.{jpg,png}", vec!["/a.jpg", "/b.png"]),
            ("[abd]*.txt", vec![]),
            ("[abc]*.txt", vec!["/c.txt"]),
            ("ext:md", vec!["/ext:md"]),
        ] {
            let mut paths: Vec<_> = provider
                .find("/", pattern)
                .await
                .unwrap()
                .into_iter()
                .map(|e| e.path)
                .collect();
            paths.sort_unstable();
            assert_eq!(paths, expected, "{pattern}");
        }
        assert_eq!(sent(&state, "GET /api/search?"), 0);
    }

    /// Bam D6: a search that does not end within the page cap is answered by
    /// the walk, not by the pages read so far.
    #[tokio::test]
    async fn a_search_past_the_page_cap_walks_the_listings() {
        let (state, mut provider) = connected().await;
        add_file(&state, "report.txt", None, b"1");
        state.lock().unwrap().search_never_ends = true;
        let found = provider.find("/", "report").await.unwrap();
        let paths: Vec<_> = found.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["/report.txt"]);
        assert_eq!(sent(&state, "GET /api/search?"), SEARCH_MAX_PAGES as usize);
    }

    /// Bam D7: after a `complete` whose answer does not say, the session
    /// status decides: stored, not stored, or not known, and only a session
    /// known not to complete is deleted.
    #[tokio::test]
    async fn an_upload_of_unknown_outcome_is_unconfirmed_and_keeps_its_session() {
        #[derive(Debug, PartialEq)]
        enum End {
            Stored,
            Failed,
            Unconfirmed,
        }
        for (answer, status_readable, end) in [
            ((504, true), true, End::Stored),
            ((504, true), false, End::Unconfirmed),
            ((504, false), true, End::Unconfirmed),
            ((500, false), true, End::Failed),
        ] {
            let (state, mut provider) = connected().await;
            {
                let mut fs = state.lock().unwrap();
                fs.complete_answer = Some(answer);
                if !status_readable {
                    fs.on_request = Some(Arc::new(|line, fs| {
                        if line.ends_with("/status") {
                            fs.unavailable = 1;
                        }
                    }));
                }
            }
            let local = temp_with(&[7u8; 1_500]);
            let result = provider
                .upload(local.path().to_str().unwrap(), "/large.bin", None)
                .await;
            let got = match &result {
                Ok(()) => End::Stored,
                Err(e) if crate::providers::was_applied(e) => End::Unconfirmed,
                Err(_) => End::Failed,
            };
            assert_eq!(got, end, "{answer:?}, {status_readable}: {result:?}");
            assert_eq!(
                sent(&state, "DELETE /api/upload/"),
                usize::from(end == End::Failed),
                "{answer:?}, {status_readable}"
            );
        }
    }

    /// Bam D8: a row that says it is in another folder is not the item asked.
    #[tokio::test]
    async fn a_row_of_another_folder_is_not_the_item_asked() {
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        add_folder(&state, "b", None);
        add_file(&state, "f.txt", Some(&a), b"a");
        state.lock().unwrap().q_ignores_folder = true;
        assert!(!provider.exists("/f.txt").await.unwrap());
        assert!(!provider.exists("/b/f.txt").await.unwrap());
        assert!(provider.exists("/a/f.txt").await.unwrap());
    }

    /// Bam D9: emptying the trash shown purges no item trashed since.
    #[tokio::test]
    async fn a_purge_of_the_items_shown_keeps_what_was_trashed_since() {
        let (state, mut provider) = connected().await;
        let shown = add_file(&state, "shown.txt", None, b"1");
        let later = add_file(&state, "later.txt", None, b"2");
        provider.delete("/shown.txt").await.unwrap();
        let items: Vec<DosyaTrashItem> = serde_json::from_value(serde_json::json!([
            { "id": shown, "isFolder": false, "name": "shown.txt" }
        ]))
        .unwrap();
        provider.delete("/later.txt").await.unwrap();
        assert_eq!(provider.purge_trash_items(&items).await.unwrap(), 1);
        let fs = state.lock().unwrap();
        assert_eq!(fs.files.len(), 1);
        assert_eq!(fs.files[0].id, later);
    }

    /// Bam D10: an empty page before the last one stated is an error.
    #[tokio::test]
    async fn an_empty_page_before_the_last_one_is_an_error() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        state.lock().unwrap().stated_pages = Some(3);
        let err = provider.list("/").await.unwrap_err();
        assert!(
            matches!(err, ProviderError::ServerError(ref m) if m.contains("not complete")),
            "{err:?}"
        );
    }

    /// The storage sends fewer bytes than Dosya lists, in an answer that
    /// agrees with itself, with its length or without: nothing is saved, and
    /// the local file stays.
    #[tokio::test]
    async fn a_download_shorter_than_the_listed_size_replaces_nothing() {
        let (state, mut provider) = connected().await;
        let id = add_file(&state, "a.txt", None, b"hello world");
        state.lock().unwrap().files[0].versions = vec![(7, b"seven bytes".to_vec())];
        state.lock().unwrap().storage_cut = Some(5);
        let dir = tempfile::tempdir().unwrap();
        for (how, chunked) in ["download", "resume", "version", "memory"]
            .into_iter()
            .flat_map(|how| [(how, false), (how, true)])
        {
            state.lock().unwrap().storage_chunked = chunked;
            let out = dir.path().join(format!("{how}-{chunked}"));
            std::fs::write(&out, b"kept").unwrap();
            let out_path = out.to_str().unwrap();
            let refused = match how {
                "download" => provider.download("/a.txt", out_path, None).await,
                "resume" => provider.resume_download("/a.txt", out_path, 0, None).await,
                "version" => {
                    provider
                        .download_version("/a.txt", &format!("{id}:7"), out_path)
                        .await
                }
                _ => provider.download_to_bytes("/a.txt").await.map(|_| ()),
            };
            assert!(
                matches!(refused, Err(ProviderError::TransferFailed(ref m))
                    if m.contains("lists 11 bytes") || m.contains("ended at 5 of 11 bytes")),
                "{how}, chunked {chunked}: {refused:?}"
            );
            assert_eq!(
                std::fs::read(&out).unwrap(),
                b"kept",
                "{how}, chunked {chunked}"
            );
        }
    }

    /// A file replaced between the listing and the download is not a short
    /// answer: the new one comes, whole.
    #[tokio::test]
    async fn a_file_replaced_before_its_download_comes_as_it_is_now() {
        for how in ["download", "resume", "memory"] {
            let (state, mut provider) = connected().await;
            add_file(&state, "a.txt", None, b"old");
            state.lock().unwrap().on_request = Some(Arc::new(|line, fs| {
                if line.ends_with("/download") && fs.files[0].version == 1 {
                    fs.files[0].version = 2;
                    fs.files[0].data = b"the new file".to_vec();
                }
            }));
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("a.txt");
            let out_path = out.to_str().unwrap();
            let got = match how {
                "download" => {
                    provider.download("/a.txt", out_path, None).await.unwrap();
                    std::fs::read(&out).unwrap()
                }
                "resume" => {
                    provider
                        .resume_download("/a.txt", out_path, 0, None)
                        .await
                        .unwrap();
                    std::fs::read(&out).unwrap()
                }
                _ => provider.download_to_bytes("/a.txt").await.unwrap(),
            };
            assert_eq!(got, b"the new file", "{how}");
        }
    }

    /// An answer without one of its arrays is not an empty folder: nothing
    /// is listed as empty, and no folder is removed on the strength of it.
    #[tokio::test]
    async fn an_answer_without_its_arrays_is_not_an_empty_folder() {
        for missing in ["files", "folders"] {
            let (state, mut provider) = connected().await;
            let docs = add_folder(&state, "docs", None);
            // The one thing inside is in the array the answer leaves out.
            if missing == "files" {
                add_file(&state, "a.txt", Some(&docs), b"a");
            } else {
                add_folder(&state, "sub", Some(&docs));
            }
            provider.list("/docs").await.unwrap();
            // Only the emptiness check of `rmdir`: the way there is whole.
            let inside = format!("folder_id={docs}");
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                fs.omit_array = line.contains(&inside).then_some(missing);
            }));
            for refused in [
                provider.list("/docs").await.map(|_| ()),
                provider.rmdir("/docs").await,
            ] {
                assert!(
                    matches!(refused, Err(ProviderError::ParseError(_))),
                    "{missing}: {refused:?}"
                );
            }
            assert_eq!(sent(&state, "DELETE "), 0, "{missing}");
        }
    }

    /// The same for the folder tree and the search.
    #[tokio::test]
    async fn a_search_without_its_arrays_is_not_an_empty_result() {
        for (route, missing) in [
            ("GET /api/folders/tree", "folders"),
            ("GET /api/search", "files"),
            ("GET /api/search", "folders"),
        ] {
            let (state, mut provider) = connected().await;
            add_file(&state, "report.txt", None, b"1");
            state.lock().unwrap().on_request = Some(Arc::new(move |line, fs| {
                fs.omit_array = line.starts_with(route).then_some(missing);
            }));
            let found = provider.find("/", "report").await;
            assert!(
                matches!(found, Err(ProviderError::ParseError(_))),
                "{route} without {missing}: {found:?}"
            );
        }
    }

    /// Tree and search rows that do not say their folder get no path: not
    /// the one of a root item of that name, which may be another item.
    #[tokio::test]
    async fn a_row_that_does_not_say_its_folder_is_not_put_in_the_root() {
        let (state, mut provider) = connected().await;
        let a = add_folder(&state, "a", None);
        add_folder(&state, "report-old", Some(&a));
        add_file(&state, "report.txt", Some(&a), b"inside a");
        state.lock().unwrap().rows_without_parent = true;
        let found = provider.find("/", "report").await.unwrap();
        assert!(found.is_empty(), "{found:?}");
        provider.list("/a").await.unwrap();
        assert!(
            provider.paths.get("/report-old").is_none(),
            "a folder of /a is cached as one of the root"
        );
        state.lock().unwrap().rows_without_parent = false;
        let mut paths: Vec<_> = provider
            .find("/", "report")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["/a/report-old", "/a/report.txt"]);
    }

    /// The first page sent for every page, with the page count stated: the
    /// listing is an error, not the first page alone.
    #[tokio::test]
    async fn a_page_sent_again_with_a_page_count_is_an_error() {
        let (state, mut provider) = connected().await;
        for name in ["a.txt", "b.txt", "c.txt"] {
            add_file(&state, name, None, b"1");
        }
        {
            let mut fs = state.lock().unwrap();
            fs.per_page = 1;
            fs.ignore_page = true;
        }
        let err = provider.list("/").await.unwrap_err();
        assert!(
            matches!(err, ProviderError::ServerError(ref m) if m.contains("not complete")),
            "{err:?}"
        );
    }

    /// Bam D11: a folder purge that says it only trashed is sent once more,
    /// then reported.
    #[tokio::test]
    async fn a_folder_purge_that_only_trashed_is_not_a_success() {
        let (state, mut provider) = connected().await;
        add_folder(&state, "one", None);
        state.lock().unwrap().purges_that_only_trash = 1;
        assert!(provider.delete_permanent("/one").await.unwrap());
        assert!(state.lock().unwrap().folders.is_empty());
        add_folder(&state, "two", None);
        state.lock().unwrap().purges_that_only_trash = 2;
        let err = provider.delete_permanent("/two").await.unwrap_err();
        assert!(err.to_string().contains("did not purge"), "{err}");
    }

    /// Bam D12: a copy whose answer has no name ends under the name asked.
    #[tokio::test]
    async fn a_copy_that_does_not_say_its_name_ends_under_the_name_asked() {
        let (state, mut provider) = connected().await;
        add_file(&state, "a.txt", None, b"a");
        state.lock().unwrap().copy_ignores_name = true;
        provider.server_copy("/a.txt", "/b.txt").await.unwrap();
        let fs = state.lock().unwrap();
        let names: Vec<_> = fs.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "b.txt"]);
    }
}
