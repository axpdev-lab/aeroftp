//! FileLu Cloud Storage Provider
//!
//! Implements StorageProvider for FileLu using the REST API.
//! Authentication: API key passed as query parameter `key=`.
//! No OAuth flow required: user generates API key from account settings.
//!
//! API Base: https://filelu.com/api
//! Folders: identified by `fld_id` (u64), root = 0
//! Files: identified by `file_code` (String)
//! Upload: 2-step: get upload server URL, then multipart POST
//! Download: get direct link, then stream

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::multipart;
use secrecy::ExposeSecret;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};
use tracing::info;

use super::{
    send_with_retry, send_with_retry_replayable, FileLuConfig, FileVersion, HttpRetryConfig,
    ProviderError, ProviderType, RemoteEntry, ShareLinkOptions, ShareLinkResult, StorageInfo,
    StorageProvider,
};

const API_BASE: &str = "https://filelu.com/api";
/// Maximum number of cached path entries to prevent unbounded memory growth.
const PATH_CACHE_MAX: usize = 10_000;
/// Files asked per page of a listing, and the most a listing reads.
const LIST_PAGE: usize = 1_000;
/// Codes asked in one `file/info`: it leaves out those after the fiftieth
/// without saying so (measured 2027-01-02).
const INFO_CODES: usize = 50;
const MAX_LIST_ENTRIES: usize = 10_000;
/// How long the id or code read for a path is used again. FileLu answers the
/// id of a folder that was moved or deleted elsewhere with its content all
/// the same (measured 2027-01-02), so an old one would name another place.
const CACHE_TRUST: Duration = Duration::from_secs(60);

fn incomplete_listing_error() -> ProviderError {
    ProviderError::ParseError("FileLu listing is incomplete or inconsistent".into())
}

fn filelu_log(msg: &str) {
    info!("[FILELU] {}", msg);
}

/// A warning a successful call cannot return: to the log, which is what the
/// GUI shows, and to the pending warnings the CLI and MCP render
/// ([`super::take_warnings`]). Either alone misses one of them.
fn warn_user(message: String) {
    tracing::warn!("{message}");
    super::report_warning(message);
}

/// Redact the FileLu API key from any text that may embed it. The key travels
/// as a `key=` query parameter, and `reqwest::Error`'s `Display` appends
/// `for url (...)` including the full query string, so the value must be
/// scrubbed before it can reach a `ProviderError` message or a log line.
fn redact_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find("key=") {
        let (head, tail) = rest.split_at(idx + "key=".len());
        out.push_str(head);
        out.push_str("***");
        let end = tail
            .find(['&', ')', ' ', '"', '\n', '\r', '\t'])
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

// ─── API Response Types ──────────────────────────────────────────────────

/// Generic API response wrapper used by FileLu for all endpoints
#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    status: Option<u32>,
    msg: Option<String>,
    result: Option<T>,
}

/// Account information returned by /account/info
#[derive(Debug, Deserialize)]
struct AccountInfo {
    email: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    storage_used: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    storage_left: Option<u64>,
}

/// A folder entry returned by /folder/list
#[derive(Debug, Deserialize)]
struct FolderEntry {
    fld_id: u64,
    name: Option<String>,
    /// Folder token used for password-protecting the folder
    fld_token: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_boolish",
        alias = "has_password",
        alias = "is_password",
        alias = "password_protected",
        alias = "fld_password_protected"
    )]
    password_protected: Option<bool>,
}

/// A deleted file entry returned by /files/deleted
#[derive(Debug, Deserialize, serde::Serialize, Clone)]
pub struct DeletedFileEntry {
    pub file_code: Option<String>,
    pub name: Option<String>,
    /// When the file went to the trash, as a UTC instant (see
    /// [`filelu_time_to_utc`]).
    #[serde(default, deserialize_with = "deserialize_filelu_time")]
    pub deleted: Option<String>,
    /// Seconds since the file went to the trash. The trash used to send this
    /// field; on 2026-11-01 it sent `deleted_ago_hours` instead, which
    /// [`FileLuProvider::list_deleted_files`] carries over in seconds, so the
    /// frontend reads one field whichever the server sent.
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    pub deleted_ago_sec: Option<u64>,
    /// `deleted_ago_hours` (a number or a string, possibly with a fraction)
    /// in seconds. Read only, never sent on to the frontend.
    #[serde(
        default,
        rename(deserialize = "deleted_ago_hours"),
        deserialize_with = "deserialize_opt_hours_as_secs",
        skip_serializing
    )]
    deleted_ago_hours_as_secs: Option<u64>,
}

/// What [`FileLuProvider::empty_trash`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrashEmptied {
    /// Files permanently deleted.
    pub deleted: usize,
    /// Trash rows left in place because they carry no usable file code.
    pub left_without_code: usize,
}

/// A file entry returned by /folder/list
/// FileLu API fields: name, size (int or string), uploaded (date string)
#[derive(Debug, Deserialize)]
struct FileEntry {
    file_code: Option<String>,
    name: Option<String>,
    /// Only `file/list` states it: `folder/list` leaves it out.
    #[serde(default, deserialize_with = "deserialize_stated_size")]
    size: Option<u64>,
    /// A UTC instant (see [`filelu_time_to_utc`]).
    #[serde(default, deserialize_with = "deserialize_filelu_time")]
    uploaded: Option<String>,
    /// Content hash returned by FileLu API: used for sync comparison
    /// since FileLu does not preserve original file mtime on upload.
    hash: Option<String>,
    /// Folder ID this file belongs to. `file/list` answers an id it does not
    /// know with files of the whole account (see [`refuse_other_folders`]).
    /// FileLu API returns this as string "0" or number 0: use flexible deserializer
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    fld_id: Option<u64>,
    link: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_boolish")]
    only_me: Option<bool>,
    #[serde(
        rename = "public",
        default,
        deserialize_with = "deserialize_opt_boolish"
    )]
    is_public: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_boolish",
        alias = "has_password",
        alias = "is_password",
        alias = "password_protected",
        alias = "file_password_protected"
    )]
    password_protected: Option<bool>,
}

/// `file/list`: the files of a folder with their sizes. Its `results_total`
/// is not read: it counted 723 for a folder of 250 files (2027-01-02).
#[derive(Debug, Deserialize)]
struct FileListResult {
    files: Vec<FileEntry>,
}

/// A row of `file/info`.
#[derive(Debug, Deserialize)]
struct FileInfoEntry {
    filecode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_stated_size")]
    size: Option<u64>,
    hash: Option<String>,
}

/// `folder/list` by folder id.
#[derive(Debug, Deserialize)]
struct FolderListResult {
    files: Vec<FileEntry>,
    folders: Vec<FolderEntry>,
    /// The files of the folder, over all pages. Folders are not counted, and
    /// every page lists all of them.
    total_files: Option<usize>,
    /// Derived locally, never accepted from the API response.
    #[serde(skip)]
    truncated: bool,
}

impl FolderListResult {
    /// Keep a bounded, unique prefix for display. Only a listing with as many
    /// different files as the total it states proves that a name is absent.
    fn validate(&mut self) {
        let mut codes = HashSet::new();
        let mut ids = HashSet::new();
        let before = (self.files.len(), self.folders.len());
        self.files.truncate(MAX_LIST_ENTRIES);
        self.folders.truncate(MAX_LIST_ENTRIES);
        self.files.retain(|f| {
            f.name.as_deref().is_some_and(|name| !name.is_empty())
                && f.file_code
                    .as_ref()
                    .is_some_and(|code| !code.is_empty() && codes.insert(code.clone()))
        });
        self.folders.retain(|d| {
            d.name.as_deref().is_some_and(|name| !name.is_empty()) && ids.insert(d.fld_id)
        });
        self.truncated |= before != (self.files.len(), self.folders.len())
            || self.total_files != Some(self.files.len());
    }

    /// Refuse to put a file under the name of a folder: FileLu would keep both
    /// side by side, at one path of ours. Every page lists all the folders, so
    /// an incomplete listing of files settles this too.
    fn refuse_a_folder_named(&self, name: &str, path: &str) -> Result<(), ProviderError> {
        if self.folders.iter().any(|d| d.name.as_deref() == Some(name)) {
            return Err(ProviderError::InvalidPath(format!(
                "{path} is a folder on FileLu: a file cannot take its name"
            )));
        }
        Ok(())
    }

    fn require_complete(self) -> Result<Self, ProviderError> {
        if self.truncated {
            Err(incomplete_listing_error())
        } else {
            Ok(self)
        }
    }
}

/// Stop on a file of another folder in the listing of `fld_id`: its code
/// would make the operation act on a file the path does not name.
fn refuse_other_folders(files: &[FileEntry], fld_id: u64) -> Result<(), ProviderError> {
    if files.iter().any(|f| f.fld_id != Some(fld_id)) {
        return Err(ProviderError::ServerError(
            "FileLu answered the listing of a folder with files of another one: the operation \
             was stopped"
                .to_string(),
        ));
    }
    Ok(())
}

/// Top-level upload server response from /upload/server
/// NOTE: sess_id is at response root, result is a plain URL string.
#[derive(Debug, Deserialize)]
struct UploadServerResponse {
    status: Option<u32>,
    msg: Option<String>,
    sess_id: Option<String>,
    result: Option<String>, // the upload URL
}

#[derive(Debug, Deserialize)]
struct StatusOnlyResponse {
    status: Option<u32>,
}

/// Upload response entry returned by upload CGI endpoint
#[derive(Debug, Deserialize)]
struct UploadResultEntry {
    file_code: Option<String>,
    file_status: Option<String>,
}

/// Direct download link response from /file/direct_link
#[derive(Debug, Deserialize)]
struct DirectLinkResult {
    url: Option<String>,
}

/// `file/versions?file_code=`: the earlier versions of a file, newest first.
/// The current one is not among them. Measured 2026-11-01 (undocumented).
#[derive(Debug, Deserialize)]
struct VersionsResult {
    /// `None` when FileLu leaves the key out: a listing reads that as no
    /// versions, a deletion's check cannot.
    #[serde(default)]
    versions: Option<Vec<VersionEntry>>,
}

#[derive(Debug, Deserialize)]
struct VersionEntry {
    /// A file code of its own: `file/direct_link` downloads the version by
    /// it, `file/version_restore` and `file/version_delete` take it as
    /// `version_code`.
    code: Option<String>,
    #[serde(default, deserialize_with = "deserialize_size")]
    size: u64,
    /// When this content was uploaded (`replaced` is when a newer one took
    /// its place), as a UTC instant (see [`filelu_time_to_utc`]).
    #[serde(default, deserialize_with = "deserialize_filelu_time")]
    uploaded: Option<String>,
}

/// FileLu lists only past versions (live 2026-11-16: three uploads, two
/// versions); the versions dialog reads row 0 as the current one, so the
/// file comes first, then the versions newest first.
/// The current row is the file the versions were read for, from that same
/// lookup, bound to its file code ([`super::bind_version_to_file`]): its
/// download refuses another file that took the path since.
fn versions_in_dialog_order(versions: Vec<VersionEntry>, entry: &CacheEntry) -> Vec<FileVersion> {
    let mut past: Vec<FileVersion> = versions
        .into_iter()
        .filter_map(|v| {
            Some(FileVersion {
                id: v.code?,
                modified: v.uploaded,
                size: v.size,
                modified_by: None,
                deleted: false,
            })
        })
        .collect();
    past.sort_by_key(|v| std::cmp::Reverse(super::version_time_millis(v.modified.as_deref())));
    let current = FileVersion {
        id: super::bind_version_to_file(&entry.file_code, super::CURRENT_VERSION_ID),
        modified: entry.modified.clone(),
        size: entry.size,
        modified_by: None,
        deleted: false,
    };
    std::iter::once(current).chain(past).collect()
}

/// Folder create response. FileLu inconsistently returns `fld_id` either as a
/// JSON number or as a string (same as `deleted_ago_sec`, `size`, etc.), so we
/// use the same tolerant deserializer to accept both shapes.
#[derive(Debug, Deserialize)]
struct FolderCreateResult {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    fld_id: Option<u64>,
}

/// [`deserialize_size`] of a `size` that is stated: `None` otherwise, never 0.
fn deserialize_stated_size<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<u64>, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::Null => Ok(None),
        size => deserialize_size(size)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

/// Deserializer for `size` which FileLu sometimes returns as string, sometimes as integer.
fn deserialize_size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    use serde::de::Unexpected;
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Number(n) => Ok(n.as_u64().unwrap_or(0)),
        serde_json::Value::String(s) => s
            .parse::<u64>()
            .map_err(|_| serde::de::Error::invalid_value(Unexpected::Str(&s), &"a numeric string")),
        _ => Ok(0),
    }
}

/// A FileLu time (`uploaded`, `deleted`) as the UTC instant it names.
///
/// FileLu writes its times as `YYYY-MM-DD HH:MM:SS` with no zone, on the
/// clock of US Eastern (America/New_York), not UTC: a file uploaded at
/// 10:31 UTC on 2026-11-01 was listed as `05:31` (EST, UTC-5), and two files
/// uploaded at about 20:29 and 09:00 UTC in April 2026 were listed at 16:29
/// and 05:00 (EDT, UTC-4). The single parser reads a zoneless time as UTC,
/// so without this the times showed 4 or 5 hours early. The result is RFC
/// 3339 with `Z`, which the parser and the frontend read as UTC. Any other
/// shape is returned unchanged: only the exact form FileLu writes is
/// converted, so a time that already carries a zone is never shifted twice.
fn filelu_time_to_utc(raw: &str) -> String {
    let text = raw.trim();
    let bytes = text.as_bytes();
    let exact_shape = bytes.len() == 19
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            10 => *b == b' ',
            13 | 16 => *b == b':',
            _ => b.is_ascii_digit(),
        });
    if !exact_shape {
        return raw.to_string();
    }
    // The parser reads the zoneless wall-clock time as if it were UTC; the
    // Eastern offset of that wall-clock time then gives the real instant.
    let Some(wall) = crate::parse_remote_datetime(text).map(|dt| dt.naive_utc()) else {
        return raw.to_string();
    };
    (wall + chrono::Duration::hours(us_eastern_offset_hours(wall)))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// The instant AeroFTP 4.2.6 and earlier read for a FileLu time naming
/// `instant`: FileLu's Eastern wall-clock string taken as UTC, 4 or 5 hours
/// early. AeroCloud transfer receipts written by those versions hold this
/// reading as the remote file's time, and AeroCloud uses it to recognize such
/// a receipt instead of taking every older FileLu file for one changed on
/// the server. None for an instant [`filelu_time_to_utc`] never produces (the
/// standard-time occurrence of the repeated November hour).
pub(crate) fn pre_utc_fix_reading(
    instant: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    // Daylight first: an instant in the hour after the March switch has a
    // second, standard-time preimage in the skipped hour, which FileLu never
    // writes.
    [EDT_HOURS_BEHIND_UTC, EST_HOURS_BEHIND_UTC]
        .into_iter()
        .find_map(|offset_hours| {
            let wall = (instant - chrono::Duration::hours(offset_hours)).naive_utc();
            (us_eastern_offset_hours(wall) == offset_hours).then(|| wall.and_utc())
        })
}

/// Hours US Eastern daylight time (EDT) is behind UTC.
const EDT_HOURS_BEHIND_UTC: i64 = 4;
/// Hours US Eastern standard time (EST) is behind UTC.
const EST_HOURS_BEHIND_UTC: i64 = 5;

/// Hours the US Eastern wall-clock time `wall` is behind UTC: see
/// [`us_eastern_daylight_time`].
fn us_eastern_offset_hours(wall: chrono::NaiveDateTime) -> i64 {
    if us_eastern_daylight_time(wall) {
        EDT_HOURS_BEHIND_UTC
    } else {
        EST_HOURS_BEHIND_UTC
    }
}

/// Whether the US Eastern wall-clock time `wall` is daylight time (EDT,
/// UTC-4) under the US rule in force since 2007: from 02:00 local on the
/// second Sunday of March to 02:00 local on the first Sunday of November.
///
/// Two wall-clock hours have no single answer. The March hour 02:00-02:59
/// never shows on an Eastern clock, so FileLu cannot write it: it reads as
/// standard time, an arbitrary choice kept only so that every input has an
/// answer. The November hour 01:00-01:59 shows twice, first in daylight and
/// then in standard time, and the string alone cannot tell the two apart: it
/// reads as daylight time, the earlier of the two instants.
fn us_eastern_daylight_time(wall: chrono::NaiveDateTime) -> bool {
    use chrono::{Datelike, NaiveDate, Weekday};
    let year = wall.year();
    let start = NaiveDate::from_weekday_of_month_opt(year, 3, Weekday::Sun, 2)
        .and_then(|day| day.and_hms_opt(3, 0, 0));
    let end = NaiveDate::from_weekday_of_month_opt(year, 11, Weekday::Sun, 1)
        .and_then(|day| day.and_hms_opt(2, 0, 0));
    match (start, end) {
        (Some(start), Some(end)) => wall >= start && wall < end,
        _ => false,
    }
}

/// Deserializer for a FileLu time field: see [`filelu_time_to_utc`].
fn deserialize_filelu_time<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.map(|raw| filelu_time_to_utc(&raw)))
}

/// Deserializer for an age in hours (number or string, possibly with a
/// fraction) as whole seconds.
fn deserialize_opt_hours_as_secs<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<u64>, D::Error> {
    let hours = match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    Ok(hours
        .filter(|h| h.is_finite() && *h >= 0.0)
        .map(|h| (h * 3600.0).round() as u64))
}

/// Deserializer for optional numeric fields that may arrive as number, string or null.
fn deserialize_opt_u64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => {
            if let Some(value) = n.as_u64() {
                Ok(Some(value))
            } else if let Some(value) = n.as_f64() {
                if value.is_finite() && value >= 0.0 {
                    Ok(Some(value.trunc() as u64))
                } else {
                    Ok(None)
                }
            } else {
                Ok(None)
            }
        }
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if let Ok(value) = trimmed.parse::<u64>() {
                Ok(Some(value))
            } else if let Ok(value) = trimmed.parse::<f64>() {
                if value.is_finite() && value >= 0.0 {
                    Ok(Some(value.trunc() as u64))
                } else {
                    Ok(None)
                }
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

/// Deserializer for optional bool fields encoded as bool/number/string.
fn deserialize_opt_boolish<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<bool>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Bool(b) => Ok(Some(b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(i != 0))
            } else if let Some(f) = n.as_f64() {
                Ok(Some(f != 0.0))
            } else {
                Ok(None)
            }
        }
        serde_json::Value::String(s) => {
            let normalized = s.trim().to_ascii_lowercase();
            match normalized.as_str() {
                "1" | "true" | "yes" | "on" | "private" | "only_me" => Ok(Some(true)),
                "0" | "false" | "no" | "off" | "public" | "sharing" => Ok(Some(false)),
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

// ─── Path Cache ──────────────────────────────────────────────────────────

/// One entry in the path cache (file or directory)
#[derive(Debug, Clone)]
struct CacheEntry {
    is_dir: bool,
    fld_id: u64,               // Valid when is_dir = true
    fld_token: Option<String>, // folder token for password protection
    file_code: String,         // Valid when is_dir = false
    size: u64,
    modified: Option<String>,
    /// Content hash returned by FileLu: enables hash-based sync comparison
    /// for files whose `modified` reflects upload time rather than original mtime.
    hash: Option<String>,
    /// When the path was read, from the root down (see [`CACHE_TRUST`]).
    read_at: Instant,
}

impl CacheEntry {
    fn is_recent(&self) -> bool {
        self.read_at.elapsed() < CACHE_TRUST
    }

    /// The file code of the file `path`.
    fn code(&self, path: &str) -> Result<&str, ProviderError> {
        if self.is_dir || self.file_code.is_empty() {
            return Err(ProviderError::InvalidPath(format!(
                "Path is a directory: {path}"
            )));
        }
        Ok(&self.file_code)
    }
}

/// The MD5 of a file's content, taken from the `hash` FileLu returns for it.
///
/// FileLu does not document the field. Measured on 2026-11-01 from 0 B to
/// 200 MiB: it is the 32 hex characters of the content MD5 followed by a
/// number, the folder id in a folder listing and the size in `file/info`
/// (the suffix changes when the file moves, not when it is renamed). The
/// digest is accepted only when the suffix is one of the numbers the caller
/// knows for this file, so a change of format on FileLu's side reads as "no
/// checksum" instead of a wrong one.
fn md5_from_filelu_hash(hash: &str, expected_suffixes: &[u64]) -> Option<String> {
    let (digest, suffix) = (hash.get(..32)?, hash.get(32..)?);
    if !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let suffix: u64 = suffix.parse().ok()?;
    expected_suffixes
        .contains(&suffix)
        .then(|| digest.to_ascii_lowercase())
}

/// The FileLu operation a name is about to go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameOp {
    Upload,
    FileRename,
    FolderCreate,
}

/// Why FileLu would store `name` as something else through `op`, or `None`
/// when it keeps it. Measured on 2026-11-01 over every ASCII punctuation
/// mark, a tab, edge spaces and non-ASCII letters (WebDAV kept all of them,
/// so the storage can hold them and only the API changes them). Refusing up
/// front is the only way to keep a file findable under the name it was
/// given: after the call the item exists under the other name. A backslash,
/// which FileLu also mangles, never reaches here: a path reads it as a
/// separator. Folder rename is not listed because it was not measured;
/// `settle_upload` still checks the name an upload produced, for a change
/// not listed here.
fn filelu_name_refusal(name: &str, op: NameOp) -> Option<String> {
    // Measured 2027-01-02: only the upload converts, so an NFD name became a
    // new version of the file with the NFC one; folder/create and both
    // renames keep the form they are given.
    if op == NameOp::Upload && !unicode_normalization::is_nfc(name) {
        return Some(format!(
            "FileLu cannot store the name '{name}': it is written with separate accents (Unicode \
             NFD), and its upload joins them to the letters (NFC), which is another name. Rename \
             the file, typing the accented letters again."
        ));
    }
    let mut reasons: Vec<&str> = Vec::new();
    if name.chars().any(|c| c > '\u{FFFF}') {
        reasons.push("it stores characters such as emoji as '?'");
    }
    match op {
        NameOp::Upload => {
            if name.contains(['\'', '`', '<', '>', '\t']) {
                reasons.push("its upload removes ', `, <, > and tabs");
            }
            if name.starts_with(' ') || name.ends_with(' ') {
                reasons.push("its upload removes leading and trailing spaces");
            }
        }
        NameOp::FileRename => {
            if name.contains(['\'', '"', '(', ')', '<', '>']) {
                reasons.push("its rename stores ', \", (, ), < and > as HTML entities");
            }
        }
        NameOp::FolderCreate => {}
    }
    (!reasons.is_empty()).then(|| {
        format!(
            "FileLu cannot store the name '{}': {}. Choose a name without those characters.",
            name,
            reasons.join("; ")
        )
    })
}

// ─── Provider ────────────────────────────────────────────────────────────

pub struct FileLuProvider {
    config: FileLuConfig,
    /// Account-info email, retained for durable download provenance. Until a
    /// server identifies its account, only this provider instance can resume.
    resume_account: String,
    authenticated_account: Option<String>,
    client: reqwest::Client,
    connected: bool,
    /// Current working directory (virtual path, e.g. "/Work/Projects")
    current_path: String,
    /// fld_id corresponding to current_path (0 = root)
    current_fld_id: u64,
    /// Cache: virtual path → entry metadata
    path_cache: HashMap<String, CacheEntry>,
    /// The path of the last lookup, when two items or more were listed there.
    shared_path: Option<String>,
    /// The file code of each file this session moved to the trash, by path.
    /// The trash lists a deleted file by name and code only, with no folder,
    /// so the code is the one way to name the right file there again.
    trashed_codes: HashMap<String, String>,
    /// Replaces the scheme and host of both API bases in tests.
    #[cfg(test)]
    api_origin_override: Option<String>,
}

#[cfg(test)]
thread_local! {
    static API_ORIGIN_OVERRIDE_FOR_TEST: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_api_origin_override_for_test(origin: Option<String>) {
    API_ORIGIN_OVERRIDE_FOR_TEST.with(|override_origin| {
        override_origin.replace(origin);
    });
}

impl FileLuProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: FileLuConfig) -> Self {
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
            resume_account: uuid::Uuid::new_v4().to_string(),
            authenticated_account: None,
            client,
            connected: false,
            current_path: "/".to_string(),
            current_fld_id: 0,
            path_cache: HashMap::new(),
            shared_path: None,
            trashed_codes: HashMap::new(),
            #[cfg(test)]
            api_origin_override: None,
        }
    }

    /// `API_BASE`, pointed at a local server in tests.
    fn api_base(&self, base: &'static str) -> String {
        #[cfg(test)]
        if let Some(origin) = API_ORIGIN_OVERRIDE_FOR_TEST.with(|override_origin| {
            override_origin
                .borrow()
                .clone()
                .or_else(|| self.api_origin_override.clone())
        }) {
            return base.replacen("https://filelu.com", &origin, 1);
        }
        base.to_string()
    }

    // ─── Helpers ─────────────────────────────────────────────────────────

    fn api_key(&self) -> &str {
        self.config.api_key.expose_secret()
    }

    fn api_url(&self, endpoint: &str) -> String {
        format!(
            "{}/{}?key={}",
            self.api_base(API_BASE),
            endpoint,
            self.api_key()
        )
    }

    fn api_url_with(&self, endpoint: &str, params: &[(&str, &str)]) -> String {
        let mut url = format!(
            "{}/{}?key={}",
            self.api_base(API_BASE),
            endpoint,
            self.api_key()
        );
        for (k, v) in params {
            url.push('&');
            url.push_str(k);
            url.push('=');
            // URL-encode the value
            for ch in v.chars() {
                match ch {
                    'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => url.push(ch),
                    ' ' => url.push('+'),
                    c => {
                        for byte in c.to_string().as_bytes() {
                            url.push('%');
                            url.push_str(&format!("{:02X}", byte));
                        }
                    }
                }
            }
        }
        url
    }

    fn cache_insert(&mut self, path: String, entry: CacheEntry) {
        if self.path_cache.len() >= PATH_CACHE_MAX {
            filelu_log(&format!(
                "path_cache reached {} entries, evicting all",
                self.path_cache.len()
            ));
            self.path_cache.clear();
        }
        self.path_cache.insert(path, entry);
    }

    fn normalize_path(path: &str) -> String {
        // Spaces are part of a name: ` a` and `a ` are not `a`.
        let normalized = path.replace('\\', "/");
        if normalized.is_empty() {
            return "/".to_string();
        }

        let mut segments: Vec<&str> = Vec::new();
        for segment in normalized.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    let _ = segments.pop();
                }
                _ => segments.push(segment),
            }
        }

        if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        }
    }

    fn resolve_path(&self, path: &str) -> String {
        // `normalize_path` takes `\` for a separator: a leading one is the root too.
        if path.starts_with(['/', '\\']) {
            Self::normalize_path(path)
        } else {
            let base = self.current_path.trim_end_matches('/').to_string();
            Self::normalize_path(&format!("{}/{}", base, path))
        }
    }

    async fn get_with_retry(&self, url: &str) -> Result<reqwest::Response, ProviderError> {
        self.get_with_policy(url, HttpRetryConfig::default()).await
    }

    /// These RPCs mutate even though FileLu exposes them as GET. A 5xx may
    /// follow a committed create/clone: return it without sending it again.
    async fn get_after_refusal(&self, url: &str) -> Result<reqwest::Response, ProviderError> {
        let response = self
            .get_with_policy(url, HttpRetryConfig::default().refused_only())
            .await?;
        if response.status().is_server_error() {
            return Err(ProviderError::ServerError(format!(
                "FileLu operation returned {}; it may have completed. Check the remote state before retrying.", response.status()
            )));
        }
        Ok(response)
    }

    async fn get_with_policy(
        &self,
        url: &str,
        config: HttpRetryConfig,
    ) -> Result<reqwest::Response, ProviderError> {
        let request = self.client.get(url).build().map_err(|e| {
            ProviderError::ConnectionFailed(format!("Build GET failed: {}", e.without_url()))
        })?;
        send_with_retry(&self.client, request, &config)
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("GET failed: {}", e.without_url()))
            })
    }

    async fn parse_api<T: for<'de> serde::Deserialize<'de>>(
        resp: reqwest::Response,
    ) -> Result<T, ProviderError> {
        let status = resp.status();
        let text = resp.text().await.map_http_err(|e| {
            ProviderError::NetworkError(format!(
                "Failed to read response: {}",
                redact_key(&e.to_string())
            ))
        })?;

        // The status and where parsing stopped, never the body: an answer
        // can echo the request URL, and its `key=` with it.
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "HTTP {}: an answer of {} bytes, not shown",
                status,
                text.len()
            )));
        }

        // The category and position of a parse error only: its own text can
        // quote the rejected value, an echoed request URL with its `key=`.
        let api_resp: ApiResponse<T> = serde_json::from_str(&text).map_err(|e| {
            ProviderError::ParseError(format!(
                "json: {:?} at line {}, column {} (an answer of {} bytes, not shown)",
                e.classify(),
                e.line(),
                e.column(),
                text.len()
            ))
        })?;

        match api_resp.status {
            // The status only: `msg` is server text, and FileLu has been
            // seen to quote the request in it, a bare API key included
            // (no `key=` in front, so `redact_key` does not see it).
            Some(s) if s != 200 => Err(ProviderError::ServerError(match api_resp.msg {
                Some(m) => format!("API error {s} (a message of {} bytes, not shown)", m.len()),
                None => format!("API error {s}"),
            })),
            _ => api_resp.result.ok_or_else(|| {
                ProviderError::ParseError("API response missing 'result' field".to_string())
            }),
        }
    }

    /// Match FileLu API errors that look like transient 5xx hiccups.
    ///
    /// FileLu can return:
    /// - HTTP 5xx (handled by `send_with_retry`)
    /// - HTTP 200 with body `{"status": 5xx, "msg": "..."}` (NOT handled by
    ///   `send_with_retry`, surfaces here as `ServerError`)
    ///
    /// The reference report against v3.7.3 documents `file/remove` returning
    /// HTTP 500 intermittently on a payload that exists; both representations
    /// are worth retrying once or twice before bubbling up.
    fn is_filelu_transient_5xx(err: &ProviderError) -> bool {
        let msg = match err {
            ProviderError::ServerError(s) | ProviderError::NetworkError(s) => s.as_str(),
            _ => return false,
        };
        let lower = msg.to_ascii_lowercase();
        let sanitized_api_status = lower
            .strip_prefix("filelu mutation returned api error ")
            .and_then(|status| status.parse::<u16>().ok());
        matches!(sanitized_api_status, Some(500 | 502 | 503 | 504))
            || lower.contains("http 500")
            || lower.contains("http 502")
            || lower.contains("http 503")
            || lower.contains("http 504")
            || lower.starts_with("api error 5")
            || lower.contains("internal server error")
            || lower.contains("bad gateway")
            || lower.contains("service unavailable")
            || lower.contains("gateway timeout")
    }

    /// A mutation acknowledgement may echo its URL or submitted password.
    /// Report status/parse location only; arbitrary response text is not safe
    /// even after pattern-based redaction of known token formats.
    async fn ensure_api_ok(resp: reqwest::Response) -> Result<(), ProviderError> {
        let status = resp.status();
        let text = resp.text().await.map_http_err(|e| {
            ProviderError::NetworkError(format!(
                "Failed to read mutation response: {}",
                e.without_url()
            ))
        })?;
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "HTTP {status}: FileLu mutation refused"
            )));
        }
        let parsed: StatusOnlyResponse = serde_json::from_str(&text).map_err(|e| {
            ProviderError::ParseError(format!(
                "FileLu mutation returned invalid JSON at line {}, column {}",
                e.line(),
                e.column()
            ))
        })?;
        match parsed.status {
            Some(200) => Ok(()),
            Some(status) => Err(ProviderError::ServerError(format!(
                "FileLu mutation returned API error {status}"
            ))),
            None => Err(ProviderError::ParseError(
                "FileLu mutation response has no API status".into(),
            )),
        }
    }

    /// The names a clone of `source_name` may get, in the order they are tried.
    pub(crate) fn clone_names(source_name: &str) -> Vec<String> {
        (1..=20)
            .map(|n| Self::build_clone_name(source_name, n))
            .collect()
    }

    fn build_clone_name(source_name: &str, n: usize) -> String {
        let (base, ext) = match source_name.rsplit_once('.') {
            Some((b, e)) if !b.is_empty() && !e.is_empty() => (b.to_string(), format!(".{}", e)),
            _ => (source_name.to_string(), String::new()),
        };

        if n == 1 {
            format!("{}_copy{}", base, ext)
        } else {
            format!("{}_copy{}{}", base, n, ext)
        }
    }

    /// One listing endpoint of the folder `fld_id`, a page.
    fn listing_url(&self, endpoint: &str, fld_id: u64, per_page: usize, page: usize) -> String {
        self.api_url_with(
            endpoint,
            &[
                ("fld_id", &fld_id.to_string()),
                ("per_page", &per_page.to_string()),
                ("page", &page.to_string()),
            ],
        )
    }

    /// The folders and files of `fld_id`, without the sizes. Always by id:
    /// FileLu looks a path up without regard to case, so the listing of
    /// `docs` by path was that of `Docs`, and a delete in one folder reached
    /// the other. An upload can land between two pages: a listing that does
    /// not add up is read once more.
    async fn list_folder(&self, fld_id: u64) -> Result<FolderListResult, ProviderError> {
        let listing = self.read_folder(fld_id).await?;
        if listing.truncated && listing.total_files.is_some_and(|n| n <= MAX_LIST_ENTRIES) {
            return self.read_folder(fld_id).await;
        }
        Ok(listing)
    }

    async fn read_page(
        &self,
        fld_id: u64,
        per_page: usize,
        page: usize,
    ) -> Result<FolderListResult, ProviderError> {
        let url = self.listing_url("folder/list", fld_id, per_page, page);
        let listing: FolderListResult = Self::parse_api(self.get_with_retry(&url).await?).await?;
        refuse_other_folders(&listing.files, fld_id)?;
        Ok(listing)
    }

    async fn read_folder(&self, fld_id: u64) -> Result<FolderListResult, ProviderError> {
        let mut listing = self.read_page(fld_id, LIST_PAGE, 1).await?;
        let total = listing.total_files.unwrap_or(0).min(MAX_LIST_ENTRIES);
        // The size of a page is what the first one held.
        let per_page = listing.files.len();
        let mut page = 1;
        while per_page > 0 && listing.files.len() < total {
            page += 1;
            let next = self.read_page(fld_id, per_page, page).await?;
            if next.files.is_empty() || next.total_files != listing.total_files {
                break;
            }
            listing.files.extend(next.files);
        }
        listing.validate();
        Ok(listing)
    }

    /// [`list_folder`](Self::list_folder) with the sizes, which only
    /// `file/list` states. The two are separate answers: when a file is in
    /// one and not in the other, both are read again once, and a listing that
    /// still does not add up is incomplete. A size is never guessed.
    async fn list_folder_sized(&self, fld_id: u64) -> Result<FolderListResult, ProviderError> {
        let mut listing = self.list_folder(fld_id).await?;
        if listing.files.is_empty() || self.add_sizes(&mut listing, fld_id).await? {
            return Ok(listing);
        }
        if listing.total_files.is_some_and(|n| n > MAX_LIST_ENTRIES) {
            // Incomplete already, and as incomplete if read again.
            return Ok(listing);
        }
        listing = self.read_folder(fld_id).await?;
        let agree = self.add_sizes(&mut listing, fld_id).await?;
        listing.truncated |= !agree;
        Ok(listing)
    }

    /// Join the sizes to `listing` by file code. Whether both hold the same
    /// files, each with its size. In the root `file/list` answers files of the
    /// whole account, so there the files are asked by their codes.
    async fn add_sizes(
        &self,
        listing: &mut FolderListResult,
        fld_id: u64,
    ) -> Result<bool, ProviderError> {
        if fld_id == 0 {
            return self.add_root_sizes(listing).await;
        }
        let mut sized: HashMap<String, FileEntry> = HashMap::new();
        let (mut page, mut per_page) = (1, LIST_PAGE);
        loop {
            let url = self.listing_url("file/list", fld_id, per_page, page);
            let answer: FileListResult = Self::parse_api(self.get_with_retry(&url).await?).await?;
            refuse_other_folders(&answer.files, fld_id)?;
            let (count, known) = (answer.files.len(), sized.len());
            let coded = answer.files.into_iter();
            sized.extend(coded.filter_map(|f| Some((f.file_code.clone()?, f))));
            // Nothing new: the last page, or one answered twice.
            if sized.len() == known || sized.len() >= listing.files.len() {
                break;
            }
            per_page = if page == 1 { count } else { per_page };
            page += 1;
        }
        let mut agree = sized.len() == listing.files.len();
        for file in &mut listing.files {
            let code = file.file_code.as_deref().unwrap_or_default();
            // Without its code there the two hold different files, and a size
            // the first answer stated is not checked by anything.
            let other = sized.remove(code);
            file.size = other.as_ref().and_then(|other| other.size);
            file.is_public = other.as_ref().and_then(|other| other.is_public);
            // FileLu documents the hash only here.
            file.hash = file.hash.take().or(other.and_then(|other| other.hash));
            agree &= file.size.is_some();
        }
        Ok(agree)
    }

    async fn add_root_sizes(&self, listing: &mut FolderListResult) -> Result<bool, ProviderError> {
        for files in listing.files.chunks_mut(INFO_CODES) {
            let codes: Vec<&str> = files
                .iter()
                .filter_map(|f| f.file_code.as_deref())
                .collect();
            let url = self.api_url_with("file/info", &[("file_code", &codes.join(","))]);
            let rows: Vec<FileInfoEntry> =
                Self::parse_api(self.get_with_retry(&url).await?).await?;
            for file in files {
                let row = rows
                    .iter()
                    .find(|row| row.filecode.is_some() && row.filecode == file.file_code);
                file.size = row.and_then(|row| row.size);
                file.hash = file.hash.take().or(row.and_then(|row| row.hash.clone()));
            }
        }
        Ok(listing.files.iter().all(|f| f.size.is_some()))
    }

    async fn populate_cache_for_mode(
        &mut self,
        parent_path: &str,
        mut parent_fld_id: u64,
        for_display: bool,
        cache_only: Option<&str>,
        require_complete: bool,
        mut read_at: Instant,
    ) -> Result<Vec<RemoteEntry>, ProviderError> {
        let allow_partial = for_display || (!require_complete && cache_only.is_some());
        // The whole listing is shown with the sizes. A walk reads them only
        // for a wanted file, not on the way down to a folder.
        let first = match cache_only {
            None => self.list_folder_sized(parent_fld_id).await,
            Some(_) => self.list_folder(parent_fld_id).await,
        };
        let mut result = match first {
            Ok(result) => result,
            // The id may be that of a folder replaced since: look it up again
            // from the root, and read again only under another id.
            Err(error) if cache_only.is_none() && Self::normalize_path(parent_path) != "/" => {
                self.invalidate_cache_under(parent_path);
                let folder =
                    Box::pin(self.resolve_path_entry_with(parent_path, false, false)).await?;
                if !folder.is_dir || folder.fld_id == parent_fld_id {
                    return Err(error);
                }
                parent_fld_id = folder.fld_id;
                read_at = folder.read_at;
                self.list_folder_sized(parent_fld_id).await?
            }
            Err(error) => return Err(error),
        };
        let parent_norm = Self::normalize_path(parent_path);
        let prefix = if parent_norm == "/" {
            String::new()
        } else {
            parent_norm
        };
        if cache_only.is_some_and(|wanted| {
            result.files.iter().any(|f| {
                let name = f.name.as_deref().unwrap_or_default();
                Self::normalize_path(&format!("{prefix}/{name}")) == wanted
            })
        }) {
            result = self.list_folder_sized(parent_fld_id).await?;
        }
        let result = if allow_partial {
            result
        } else {
            result.require_complete()?
        };
        let truncated = result.truncated;
        if for_display && truncated {
            let warning =
                "FileLu listing truncated or inconsistent; unlisted names are not confirmed absent";
            tracing::warn!("{warning}");
            super::report_warning(warning.into());
        }
        let mut entries: Vec<RemoteEntry> = Vec::new();

        // A refreshed lookup must not fall back to a stale cached child when
        // the new response no longer contains it. Fetch errors above preserve
        // the positive cache, while incomplete absence still errors below.
        if let Some(wanted) = cache_only {
            self.path_cache.remove(wanted);
        }
        let mut wanted_entry = None;
        // Of several folders with one name the path is the one with the lowest
        // id, in every answer: FileLu can list them in another order between
        // the content shown and a later upload.
        let mut at_path: HashMap<Option<&str>, u64> = HashMap::new();
        for folder in &result.folders {
            let id = at_path.entry(folder.name.as_deref()).or_insert(u64::MAX);
            *id = folder.fld_id.min(*id);
        }

        for folder in &result.folders {
            let name = folder.name.clone().unwrap_or_else(|| "unnamed".to_string());
            let child_norm = Self::normalize_path(&format!("{}/{}", prefix, name));

            let entry = CacheEntry {
                is_dir: true,
                fld_id: folder.fld_id,
                fld_token: folder.fld_token.clone(),
                file_code: String::new(),
                size: 0,
                modified: None,
                hash: None,
                read_at,
            };
            if at_path.get(&folder.name.as_deref()) == Some(&folder.fld_id) {
                if cache_only == Some(child_norm.as_str()) {
                    wanted_entry = Some(entry.clone());
                }
                self.cache_insert(child_norm.clone(), entry);
            }

            let mut metadata = HashMap::new();
            if let Some(is_password_protected) = folder.password_protected {
                metadata.insert(
                    "filelu_password_protected".to_string(),
                    is_password_protected.to_string(),
                );
            }

            entries.push(RemoteEntry {
                name,
                path: child_norm,
                is_dir: true,
                size: 0,
                modified: None,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: None,
                metadata,
            });
        }

        for file in &result.files {
            let name = file.name.clone().unwrap_or_else(|| "unnamed".to_string());
            let code = file.file_code.clone().unwrap_or_default();
            let child_norm = Self::normalize_path(&format!("{}/{}", prefix, name));

            let Some(size) = file.size else {
                // On the way down to a folder the sizes were not read.
                continue;
            };
            let entry = CacheEntry {
                is_dir: false,
                fld_id: parent_fld_id,
                fld_token: None,
                file_code: code,
                size,
                modified: file.uploaded.clone(),
                hash: file.hash.clone(),
                read_at,
            };
            if cache_only == Some(child_norm.as_str()) {
                wanted_entry = Some(entry.clone());
            }
            self.cache_insert(child_norm.clone(), entry);

            let mime = Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|ext| mime_from_ext(ext).to_string());

            let mut metadata = HashMap::new();
            if let Some(is_password_protected) = file.password_protected {
                metadata.insert(
                    "filelu_password_protected".to_string(),
                    is_password_protected.to_string(),
                );
            }
            if let Some(ref h) = file.hash {
                metadata.insert("content_hash".to_string(), h.clone());
            }
            if let Some(ref public_link) = file.link {
                metadata.insert("filelu_public_link".to_string(), public_link.clone());
            }
            if let Some(is_public) = file.is_public {
                metadata.insert("filelu_public".to_string(), is_public.to_string());
            }

            entries.push(RemoteEntry {
                name,
                path: child_norm,
                is_dir: false,
                size,
                modified: file.uploaded.clone(),
                permissions: file.only_me.map(|is_private| {
                    if is_private {
                        "private".to_string()
                    } else {
                        "public".to_string()
                    }
                }),
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: mime,
                metadata,
            });
        }

        self.shared_path = cache_only
            .filter(|wanted| entries.iter().filter(|e| e.path == *wanted).count() > 1)
            .map(str::to_string);

        // Last, so that a listing that fills the bounded cache leaves it there.
        if let (Some(wanted), Some(entry)) = (cache_only, wanted_entry) {
            self.cache_insert(wanted.to_string(), entry);
        }

        if truncated
            && !for_display
            && (require_complete
                || !cache_only.is_some_and(|wanted| entries.iter().any(|e| e.path == wanted)))
        {
            return Err(incomplete_listing_error());
        }
        Ok(entries)
    }

    /// The item at `path`, which may have been read up to [`CACHE_TRUST`] ago:
    /// for reads only. A change looks it up again ([`Self::resolve_now`]).
    async fn resolve_path_entry(&mut self, path: &str) -> Result<CacheEntry, ProviderError> {
        self.resolve_path_entry_mode(path, false).await
    }

    /// A positive ancestor may be followed from a capped prefix. Protected
    /// destination checks require the leaf's parent listing to be complete.
    async fn resolve_path_entry_mode(
        &mut self,
        path: &str,
        strict_leaf: bool,
    ) -> Result<CacheEntry, ProviderError> {
        self.resolve_path_entry_with(path, strict_leaf, !strict_leaf)
            .await
    }

    /// [`resolve_path_entry_mode`](Self::resolve_path_entry_mode), answering
    /// from the cache only when `cached`.
    async fn resolve_path_entry_with(
        &mut self,
        path: &str,
        strict_leaf: bool,
        cached: bool,
    ) -> Result<CacheEntry, ProviderError> {
        let norm = Self::normalize_path(path);

        if norm == "/" {
            return Ok(CacheEntry {
                is_dir: true,
                fld_id: 0,
                fld_token: None,
                file_code: String::new(),
                size: 0,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            });
        }

        // Display and positive lookups may cache entries from a capped prefix.
        // A protected destination needs a fresh, complete parent listing.
        if cached {
            if let Some(entry) = self.path_cache.get(&norm).filter(|e| e.is_recent()) {
                return Ok(entry.clone());
            }
        }

        // Walk segment by segment from root
        let segments: Vec<&str> = norm.trim_start_matches('/').split('/').collect();
        let mut current_fld_id: u64 = 0;
        let mut current_virtual = String::new();
        let mut read_at = Instant::now();
        let mut known = 0;
        // Go on from the nearest folder above read not long ago.
        if cached {
            for depth in (1..segments.len()).rev() {
                let above = format!("/{}", segments[..depth].join("/"));
                let entry = self.path_cache.get(&above);
                if let Some(entry) = entry.filter(|e| e.is_dir && e.is_recent()) {
                    (current_fld_id, read_at, known) = (entry.fld_id, entry.read_at, depth);
                    current_virtual = above;
                    break;
                }
            }
        }

        for (i, seg) in segments.iter().enumerate().skip(known) {
            let parent_virtual = if current_virtual.is_empty() {
                "/".to_string()
            } else {
                current_virtual.clone()
            };

            let child_virtual = Self::normalize_path(&format!("{}/{}", parent_virtual, seg));
            // Retain the requested match even when a full sibling listing would
            // evict earlier names from the bounded cache.
            let read = self
                .populate_cache_for_mode(
                    &parent_virtual,
                    current_fld_id,
                    false,
                    Some(&child_virtual),
                    strict_leaf && i == segments.len() - 1,
                    read_at,
                )
                .await;
            if let Err(error) = read {
                if known == 0 || matches!(error, ProviderError::ParseError(_)) {
                    return Err(error);
                }
                // The folder above may have been replaced since it was read.
                return Box::pin(self.resolve_path_entry_with(path, strict_leaf, false)).await;
            }
            let Some(entry) = self.path_cache.get(&child_virtual).cloned() else {
                // The listing succeeded without it (an incomplete one errors
                // above), so nothing cached below it exists either.
                let below = format!("{child_virtual}/");
                self.path_cache.retain(|path, _| !path.starts_with(&below));
                return Err(ProviderError::NotFound(child_virtual));
            };

            if entry.is_dir {
                current_fld_id = entry.fld_id;
            } else if i < segments.len() - 1 {
                return Err(ProviderError::InvalidPath(format!(
                    "Not a directory: {}",
                    child_virtual
                )));
            } else {
                return Ok(entry);
            }

            current_virtual = child_virtual;
        }

        self.path_cache
            .get(&norm)
            .cloned()
            .ok_or_else(|| ProviderError::NotFound(norm.to_string()))
    }

    async fn resolve_fld_id(&mut self, path: &str) -> Result<u64, ProviderError> {
        Ok(self.resolve_folder(path).await?.fld_id)
    }

    /// The item at `path` for a change, read again from the root. A folder in
    /// the trash still answers by its id, and what is uploaded or moved there
    /// is lost to view; a file code still names its file after that file, or a
    /// folder above it, was moved and another took the path. FileLu keeps items
    /// with one name side by side: the path names none of them, so nothing is
    /// changed there.
    async fn resolve_now(&mut self, path: &str) -> Result<CacheEntry, ProviderError> {
        let entry = self.resolve_path_entry_with(path, false, false).await?;
        self.refuse_shared(path)?;
        Ok(entry)
    }

    /// An error when the lookup just made of `path` found several items there.
    fn refuse_shared(&self, path: &str) -> Result<(), ProviderError> {
        if self.shared_path.as_deref() == Some(Self::normalize_path(path).as_str()) {
            return Err(Self::several_items_at(path));
        }
        Ok(())
    }

    fn several_items_at(path: &str) -> ProviderError {
        ProviderError::InvalidPath(format!(
            "FileLu holds more than one item at {path}, and the path does not say which one is \
             meant. Rename or remove the others on filelu.com first."
        ))
    }

    /// The id of the folder that an upload, a copy or a move goes into: of two
    /// with one name, the one whose content is shown.
    async fn destination_id(&mut self, path: &str) -> Result<u64, ProviderError> {
        let entry = self.resolve_path_entry_with(path, false, false).await?;
        if !entry.is_dir {
            return Err(ProviderError::InvalidPath(format!(
                "Not a directory: {path}"
            )));
        }
        Ok(entry.fld_id)
    }

    async fn resolve_folder(&mut self, path: &str) -> Result<CacheEntry, ProviderError> {
        let entry = self.resolve_path_entry(path).await?;
        if entry.is_dir {
            Ok(entry)
        } else {
            Err(ProviderError::InvalidPath(format!(
                "Not a directory: {}",
                path
            )))
        }
    }

    async fn resolve_file_code(&mut self, path: &str) -> Result<String, ProviderError> {
        let entry = self.resolve_path_entry(path).await?;
        entry.code(path).map(str::to_string)
    }

    /// The code of the file that is at `path` now, for a change of it.
    async fn file_code_now(&mut self, path: &str) -> Result<String, ProviderError> {
        let entry = self.resolve_now(path).await?;
        entry.code(path).map(str::to_string)
    }

    /// Move and/or rename `entry` from `norm_from` to `norm_to`, whose
    /// destination the caller has found free.
    async fn relocate(
        &mut self,
        entry: &CacheEntry,
        norm_from: &str,
        norm_to: &str,
        from_parent: &str,
        to_parent: &str,
    ) -> Result<(), ProviderError> {
        let old_name = norm_from.rsplit('/').next().unwrap_or("").to_string();
        let new_name = norm_to.rsplit('/').next().unwrap_or("").to_string();
        let moves = from_parent != to_parent;
        let renames = new_name != old_name;
        if moves && renames {
            // FileLu keeps two items with one name side by side, so neither
            // step may land on a taken name. The move keeps the old name, so
            // when the destination folder already holds it the rename goes
            // first, in the source folder.
            let old_name_at_destination =
                format!("{}/{}", to_parent.trim_end_matches('/'), old_name);
            if self.path_is_taken(&old_name_at_destination).await? {
                let new_name_at_source =
                    format!("{}/{}", from_parent.trim_end_matches('/'), new_name);
                if self.path_is_taken(&new_name_at_source).await? {
                    return Err(ProviderError::Other(format!(
                        "Cannot move {norm_from} to {norm_to} in two steps without two items sharing a \
                         name: {old_name_at_destination} and {new_name_at_source} both exist"
                    )));
                }
                self.rename_entry(entry, norm_from, &new_name).await?;
                self.move_entry(entry, &new_name_at_source, to_parent)
                    .await
                    .map_err(|e| {
                        ProviderError::Other(format!(
                            "renamed {norm_from} to {new_name_at_source}, but its move to {to_parent} \
                             was not confirmed, so it can be in either folder: {e}"
                        ))
                    })?;
            } else {
                self.move_entry(entry, norm_from, to_parent).await?;
                self.rename_entry(entry, &old_name_at_destination, &new_name)
                    .await
                    .map_err(|e| {
                        ProviderError::Other(format!(
                            "moved {norm_from} to {old_name_at_destination}, but its rename to \
                             {new_name} was not confirmed, so it can have either name: {e}"
                        ))
                    })?;
            }
        } else if moves {
            self.move_entry(entry, norm_from, to_parent).await?;
        } else if renames {
            self.rename_entry(entry, norm_from, &new_name).await?;
        }
        Ok(())
    }

    /// Delete `entry` for good: FileLu's API has no trash (see `delete`).
    async fn remove_entry(&mut self, entry: &CacheEntry) -> Result<(), ProviderError> {
        // FileLu's `file/remove` and `folder/delete` endpoints occasionally
        // surface intermittent 5xx responses (HTTP 500 with body `{"status":500}`
        // or HTTP 5xx with a generic body). They are provider-side hiccups and
        // succeed on a fresh attempt. `send_with_retry` already retries on
        // HTTP 5xx, but a body-level `{"status":500,"msg":"..."}` returned with
        // HTTP 200 slips through. Wrap the API-OK check in a small retry loop
        // that also matches body-level 5xx and the matching error text.
        let url = if entry.is_dir {
            self.api_url_with("folder/delete", &[("fld_id", &entry.fld_id.to_string())])
        } else {
            // v1 file/remove with remove=1. FileLu API has no soft-delete endpoint -
            // file/remove without remove=1 returns "Invalid option". Permanent delete is
            // the only API-supported delete. Trash is web-UI only on FileLu.
            self.api_url_with(
                "file/remove",
                &[("file_code", &entry.file_code), ("remove", "1")],
            )
        };

        const FILELU_DELETE_ATTEMPTS: u32 = 3;
        let mut last_err: Option<ProviderError> = None;
        for attempt in 0..FILELU_DELETE_ATTEMPTS {
            let resp = self.get_with_retry(&url).await?;
            match Self::ensure_api_ok(resp).await {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e)
                    if Self::is_filelu_transient_5xx(&e)
                        && attempt + 1 < FILELU_DELETE_ATTEMPTS =>
                {
                    let backoff_ms = 500u64 * (1u64 << attempt);
                    tracing::debug!(
                        "FileLu delete returned transient 5xx ({}), retrying after {}ms (attempt {}/{})",
                        e,
                        backoff_ms,
                        attempt + 1,
                        FILELU_DELETE_ATTEMPTS
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                    last_err = Some(e);
                }
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Remove `entry`, found at `norm`, and forget what the cache holds there.
    async fn remove_at(&mut self, norm: &str, entry: &CacheEntry) -> Result<(), ProviderError> {
        self.remove_entry(entry).await?;
        if !entry.is_dir && !entry.file_code.is_empty() {
            // Bounded like the path cache. A lost record only means a later
            // purge of that path purges nothing.
            if self.trashed_codes.len() >= PATH_CACHE_MAX {
                self.trashed_codes.clear();
            }
            self.trashed_codes
                .insert(norm.to_string(), entry.file_code.clone());
        }

        let parent = norm
            .rfind('/')
            .map(|i| {
                if i == 0 {
                    "/".to_string()
                } else {
                    norm[..i].to_string()
                }
            })
            .unwrap_or_else(|| "/".to_string());
        self.path_cache.remove(norm);
        self.invalidate_cache_under(norm);
        self.invalidate_cache_under(&parent);
        Ok(())
    }

    /// Whether `path` names an item, file or folder.
    async fn path_is_taken(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.resolve_path_entry_mode(path, true).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Move `entry`, now at `current_path`, into the folder `to_parent`
    /// under the name it has: a folder by its id, a file by its code.
    async fn move_entry(
        &mut self,
        entry: &CacheEntry,
        current_path: &str,
        to_parent: &str,
    ) -> Result<(), ProviderError> {
        let dest_fld_id = self.destination_id(to_parent).await?.to_string();
        let url = if entry.is_dir {
            self.api_url_with(
                "folder/move",
                &[
                    ("fld_id", &entry.fld_id.to_string()),
                    ("dest_fld_id", &dest_fld_id),
                ],
            )
        } else {
            self.api_url_with(
                "file/set_folder",
                &[
                    ("file_code", entry.code(current_path)?),
                    ("fld_id", &dest_fld_id),
                ],
            )
        };
        // Fixed ids select the same item on every attempt.
        Self::ensure_api_ok(self.get_with_retry(&url).await?).await
    }

    /// Rename `entry`, now at `current_path`, to `new_name` in the folder it
    /// is in. A file is renamed by its file code (v1 `file/rename`), which
    /// cannot pick another item; a folder by its id (v1 `folder/rename`). The
    /// v2 `folder/rename` by path looks the parent up among the top-level
    /// folders only, so below the second level it answered "Folder '<parent>'
    /// not found" for every folder.
    async fn rename_entry(
        &mut self,
        entry: &CacheEntry,
        current_path: &str,
        new_name: &str,
    ) -> Result<(), ProviderError> {
        let url = if entry.is_dir {
            self.api_url_with(
                "folder/rename",
                &[("fld_id", &entry.fld_id.to_string()), ("name", new_name)],
            )
        } else {
            self.api_url_with(
                "file/rename",
                &[("file_code", entry.code(current_path)?), ("name", new_name)],
            )
        };
        // Fixed ids select the same item on every attempt.
        Self::ensure_api_ok(self.get_with_retry(&url).await?).await
    }

    /// Read the folder back once after an upload and settle what it shows.
    ///
    /// - FileLu's upload changes some names (it drops `'`, a backtick, `<`,
    ///   `>`, a tab and edge spaces, and stores emoji as `?`). Under another
    ///   name the file cannot be found by the one asked for, so every later
    ///   run uploaded it again: the copy is moved to the trash and the upload
    ///   fails, saying so. Only when no file had that other name `before`:
    ///   the upload became a new version of it, and trashing the copy took
    ///   the file that was there along with all its versions.
    /// - The replaced file is still listed only where the folder keeps no
    ///   versions, and then it is a duplicate name: it is removed now that the
    ///   new copy is in place. Where versions are kept it is gone from the
    ///   listing and kept as a version, and nothing is removed.
    async fn settle_upload(
        &mut self,
        dest_dir: &str,
        fld_id: u64,
        filename: &str,
        uploaded_code: &str,
        replaced_code: Option<String>,
        before: &FolderListResult,
    ) -> Result<(), ProviderError> {
        let target = format!("{}/{}", dest_dir.trim_end_matches('/'), filename);
        let listing = match self.list_folder(fld_id).await {
            Ok(listing) => listing,
            Err(e) => {
                warn_user(format!(
                    "FileLu: {target} was uploaded, but its folder could not be read back to check \
                     the stored name{}: {e}",
                    if replaced_code.is_some() {
                        " or remove the file it replaces"
                    } else {
                        ""
                    }
                ));
                return Ok(());
            }
        };
        let listed = |code: &str| {
            listing
                .files
                .iter()
                .find(|f| f.file_code.as_deref() == Some(code))
        };
        // An incomplete listing can still identify both copies. Never
        // infer that a missing code is gone or remove an unverified copy.
        if listing.truncated
            && (listed(uploaded_code).is_none()
                || replaced_code
                    .as_deref()
                    .is_some_and(|old| listed(old).is_none()))
        {
            warn_user(format!(
                "FileLu: {target} was uploaded, but the incomplete folder listing could not confirm the file codes. No file was removed."
            ));
            return Ok(());
        }
        if let Some(stored) = listed(uploaded_code).and_then(|f| f.name.clone()) {
            if stored != filename {
                if before
                    .files
                    .iter()
                    .any(|f| f.name.as_deref() == Some(&stored))
                {
                    let url = self.api_url_with("file/versions", &[("file_code", uploaded_code)]);
                    let answer =
                        async { Self::parse_versions_api(self.get_with_retry(&url).await?).await };
                    // Said only when the versions were read and are there.
                    let kept = answer
                        .await
                        .is_ok_and(|a| a.versions.is_some_and(|v| !v.is_empty()));
                    self.invalidate_cache_under(dest_dir);
                    return Err(ProviderError::InvalidPath(format!(
                        "FileLu cannot store the name of {target}: it saved the file as \
                         '{stored}'. {}",
                        if kept {
                            "A file with that name was there: it has the new content now, and \
                             its previous content is among its versions."
                        } else {
                            "A file with that name was there, and its versions could not be read: \
                             nothing was removed, check it on FileLu."
                        }
                    )));
                }
                let url = self.api_url_with(
                    "file/remove",
                    &[("file_code", uploaded_code), ("remove", "1")],
                );
                let trashed = match self.get_with_retry(&url).await {
                    Ok(resp) => Self::ensure_api_ok(resp).await.is_ok(),
                    Err(_) => false,
                };
                self.invalidate_cache_under(dest_dir);
                return Err(ProviderError::InvalidPath(format!(
                    "FileLu cannot store the name of {target}: it saved the file as '{stored}'. {}",
                    if trashed {
                        "That copy was moved to the FileLu trash."
                    } else {
                        "Whether that copy was moved to the trash is not known: look for it in \
                         the folder and in the FileLu trash."
                    }
                )));
            }
        }
        if let Some(old) = replaced_code.filter(|old| old != uploaded_code) {
            if listed(uploaded_code).is_none() {
                // The new file is not where it was sent: the old one is then
                // the only copy under this name, and it stays.
                warn_user(format!(
                    "FileLu: {target} was uploaded, but the new file is not in the folder \
                     listing; the file it replaces was not removed"
                ));
            } else if let Some(previous) = listed(&old) {
                if previous.name.as_deref() != Some(filename) {
                    warn_user(format!(
                        "FileLu: {target} was uploaded, but the file it replaces has another name now. It was not removed."
                    ));
                    return Ok(());
                }
                let url = self.api_url_with("file/remove", &[("file_code", &old), ("remove", "1")]);
                let removed = match self.get_with_retry(&url).await {
                    Ok(resp) => Self::ensure_api_ok(resp).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = removed {
                    warn_user(format!(
                        "FileLu: {target} was uploaded, but the removal of the file it replaces, \
                         listed under the same name, was not confirmed: {e}"
                    ));
                }
                self.invalidate_cache_under(dest_dir);
            }
        }
        Ok(())
    }

    fn invalidate_cache_under(&mut self, parent: &str) {
        let prefix = Self::normalize_path(parent);
        let prefix_slash = if prefix == "/" {
            "/".to_string()
        } else {
            format!("{}/", prefix)
        };
        self.path_cache
            .retain(|k, _| !k.starts_with(&prefix_slash) && k != &prefix);
    }

    /// Direct download URL of the file at `path`, by its code. A code that is
    /// refused is read again once: the file may have been replaced since.
    async fn direct_url(&mut self, path: &str) -> Result<String, ProviderError> {
        let code = self.resolve_file_code(path).await?;
        match self.direct_url_by_code(&code).await {
            Ok(url) => Ok(url),
            Err(error) => {
                let now = self.resolve_path_entry_with(path, false, false).await?;
                if now.code(path)? == code {
                    return Err(error);
                }
                self.direct_url_by_code(&now.file_code).await
            }
        }
    }

    /// Direct download URL of the item with this file code: a file, or one
    /// of its earlier versions, which have codes of their own (v1
    /// `file/direct_link`, measured 2026-11-01).
    async fn direct_url_by_code(&self, file_code: &str) -> Result<String, ProviderError> {
        let url = self.api_url_with("file/direct_link", &[("file_code", file_code)]);
        let resp = self.get_with_retry(&url).await?;
        let result = Self::parse_api::<DirectLinkResult>(resp).await?;
        result
            .url
            .ok_or_else(|| ProviderError::TransferFailed("No download URL returned".to_string()))
    }

    /// A direct link answered with anything but 200 does not serve the whole
    /// file, and reqwest returns it like any other response.
    async fn download_response(
        resp: reqwest::Response,
    ) -> Result<reqwest::Response, ProviderError> {
        let status = resp.status();
        // A whole file comes with 200: a 204 has no body and a 206 only part.
        if status == reqwest::StatusCode::OK {
            return Ok(resp);
        }
        // Any other success carries file bytes, not an error page.
        if status.is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Download HTTP {status}: not the whole file"
            )));
        }
        let excerpt = super::error_body_excerpt(resp, 200).await;
        Err(ProviderError::TransferFailed(format!(
            "Download HTTP {status}: {}",
            redact_key(&excerpt)
        )))
    }

    /// Write what `url` serves to `local_path`, replacing it only once the
    /// whole body has arrived.
    async fn fetch_to_file(
        &self,
        url: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resp = Self::download_response(self.get_with_retry(url).await?).await?;
        let total_size = resp.content_length().unwrap_or(0);
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        use futures_util::StreamExt;
        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| {
                ProviderError::TransferFailed(format!(
                    "Download chunk error: {}",
                    redact_key(&e.to_string())
                ))
            })?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(ProviderError::IoError)?;
            downloaded += chunk.len() as u64;
            if let Some(ref cb) = on_progress {
                cb(downloaded, total_size);
            }
        }
        atomic.commit().await.map_err(ProviderError::IoError)?;
        Ok(())
    }

    /// The file at `path` and its earlier versions. A version code is only
    /// ever used after it was found here, for this file: `file/version_delete`
    /// takes the code alone, and any other code (the current file's, another
    /// file's) would name something else.
    async fn versions_of(
        &mut self,
        path: &str,
    ) -> Result<(String, CacheEntry, Vec<VersionEntry>), ProviderError> {
        let (norm, entry, versions) = self.fetch_versions(path).await?;
        Ok((norm, entry, versions.unwrap_or_default()))
    }

    /// [`versions_of`](Self::versions_of), with FileLu's `versions` key as
    /// it came: `None` when the answer left it out.
    async fn fetch_versions(
        &mut self,
        path: &str,
    ) -> Result<(String, CacheEntry, Option<Vec<VersionEntry>>), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        // The file's code is read afresh (a replace or a restore changes it),
        // from a listing that only has to contain it: a parent folder too
        // large to list whole does not stop the lookup. The cached entry is
        // left in place, so a failed listing does not lose it.
        let entry = self.resolve_path_entry_with(&norm, false, false).await?;
        if entry.is_dir || entry.file_code.is_empty() {
            return Err(ProviderError::InvalidPath(format!(
                "{norm} is not a file: only files have versions"
            )));
        }
        let url = self.api_url_with("file/versions", &[("file_code", &entry.file_code)]);
        let resp = self.get_with_retry(&url).await?;
        let result = Self::parse_versions_api(resp).await?;
        Ok((norm, entry, result.versions))
    }

    /// A `file/versions` answer, read up to [`super::VERSION_LISTING_MAX_BYTES`].
    /// Its errors name the HTTP or API status and where the JSON broke, never
    /// the body: an error page can echo the request URL, and with it the API
    /// key, and it reaches the dialog through a restore's readback.
    async fn parse_versions_api(resp: reqwest::Response) -> Result<VersionsResult, ProviderError> {
        let status = resp.status();
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "FileLu versions answer: HTTP {status}"
            )));
        }
        let text = super::version_listing_text_with(resp, |e| {
            ProviderError::NetworkError(format!(
                "Failed to read the versions answer: {}",
                redact_key(&e.without_url().to_string())
            ))
        })
        .await?;
        let api: ApiResponse<VersionsResult> = serde_json::from_str(&text).map_err(|e| {
            ProviderError::ParseError(format!(
                "FileLu versions answer is not the expected JSON ({:?} at line {}, column {})",
                e.classify(),
                e.line(),
                e.column()
            ))
        })?;
        match api.status {
            Some(s) if s != 200 => Err(ProviderError::ServerError(format!(
                "FileLu versions answer: API status {s}"
            ))),
            _ => api.result.ok_or_else(|| {
                ProviderError::ParseError("API response missing 'result' field".to_string())
            }),
        }
    }

    /// [`versions_of`](Self::versions_of), and the one named `version_id`.
    async fn version_of(
        &mut self,
        path: &str,
        version_id: &str,
    ) -> Result<(String, CacheEntry), ProviderError> {
        let (norm, entry, versions) = self.versions_of(path).await?;
        if versions
            .iter()
            .any(|v| v.code.as_deref() == Some(version_id))
        {
            Ok((norm, entry))
        } else {
            Err(ProviderError::NotFound(format!(
                "version {version_id} of {norm}"
            )))
        }
    }

    // ─── FileLu-Specific Public Methods ──────────────────────────────────

    /// Set or unset a file password. Pass empty string to remove password.
    pub async fn set_file_password(
        &mut self,
        path: &str,
        password: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let file_code = self.file_code_now(&norm).await?;
        let url = self.api_url_with(
            "file/set_password",
            &[("file_code", &file_code), ("file_password", password)],
        );
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await
    }

    /// Toggle file visibility. `only_me=true` → private, `false` → public.
    pub async fn set_file_privacy(
        &mut self,
        path: &str,
        only_me: bool,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let file_code = self.file_code_now(&norm).await?;
        let flag = if only_me { "1" } else { "0" };
        let url = self.api_url_with(
            "file/only_me",
            &[("file_code", &file_code), ("only_me", flag)],
        );
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await
    }

    /// The failure of a copy that FileLu made and that then did not get its
    /// folder or its name. It names the file code: the copy is still there,
    /// under a name of the server, and the user can only find it by that. Not
    /// a kind that is tried again, which would leave one more copy.
    fn stray_clone(code: &str, error: ProviderError) -> ProviderError {
        ProviderError::Other(format!(
            "FileLu made the copy (file code {code}), but it did not get its folder or its name: \
             {error}. Look for that copy on FileLu before trying again."
        ))
    }

    /// Clone (server-side copy) a file, under the first of `names` that the
    /// server takes (see [`Self::clone_names`]). Returns the URL of the clone.
    /// A clone that got none of them is an error: see [`Self::stray_clone`].
    pub async fn clone_file(
        &mut self,
        path: &str,
        names: &[String],
    ) -> Result<String, ProviderError> {
        if !self.connected {
            self.connect().await?;
        }
        let norm = self.resolve_path(path);
        let file_code = self.resolve_file_code(&norm).await?;

        // The clone is renamed to `<name>_copy` by FileLu's file rename, which
        // would store some characters of the name changed: refused before the
        // clone exists.
        if let Some(refusal) = names
            .first()
            .and_then(|name| filelu_name_refusal(name, NameOp::FileRename))
        {
            return Err(ProviderError::InvalidPath(refusal));
        }
        let source_parent = match norm.rfind('/') {
            Some(0) => "/".to_string(),
            Some(idx) => norm[..idx].to_string(),
            None => "/".to_string(),
        };
        let source_parent_fld_id = self.destination_id(&source_parent).await?;
        // FileLu would put the clone beside an item of the same name.
        let there = self.list_folder(source_parent_fld_id).await?;
        let taken: HashSet<&str> = there
            .files
            .iter()
            .filter_map(|f| f.name.as_deref())
            .chain(there.folders.iter().filter_map(|d| d.name.as_deref()))
            .collect();
        let names: Vec<&String> = names
            .iter()
            .filter(|name| !taken.contains(name.as_str()))
            .collect();
        if names.is_empty() {
            return Err(ProviderError::AlreadyExists(format!(
                "every name for a copy of {norm}"
            )));
        }

        let url = self.api_url_with("file/clone", &[("file_code", &file_code)]);
        let resp = self.get_after_refusal(&url).await?;
        let cloned = read_filelu_clone(resp).await?;
        let new_code = cloned.code;
        let mut out_url = cloned.url.unwrap_or_default();

        let placed = async {
            // FileLu clone defaults to root on some accounts: force same source folder.
            if source_parent_fld_id != 0 {
                let fld_id_str = source_parent_fld_id.to_string();
                let set_folder_url = self.api_url_with(
                    "file/set_folder",
                    &[("file_code", &new_code), ("fld_id", &fld_id_str)],
                );
                let set_folder_resp = self.get_with_retry(&set_folder_url).await?;
                Self::ensure_api_ok(set_folder_resp).await?;
            }

            // Keep cloned file path-unique in AeroFTP model (FileLu may allow same-name duplicates).
            let mut refused = ProviderError::Other("no name was tried".to_string());
            for candidate_name in &names {
                let rename_url = self.api_url_with(
                    "file/rename",
                    &[("file_code", &new_code), ("name", candidate_name)],
                );
                let rename_resp = self.get_with_retry(&rename_url).await?;
                match Self::ensure_api_ok(rename_resp).await {
                    Ok(()) => return Ok(()),
                    Err(error) => refused = error,
                }
            }
            Err(refused)
        }
        .await;
        // A clone that is not in its folder may be in any other.
        self.invalidate_cache_under(if placed.is_ok() {
            source_parent.as_str()
        } else {
            "/"
        });
        placed.map_err(|error| Self::stray_clone(&new_code, error))?;

        if out_url.is_empty() {
            out_url = format!("https://filelu.com/{}", new_code);
        }
        Ok(out_url)
    }

    /// Set or unset a folder password via its fld_token.
    /// Returns Err if the folder token is not available (folder not yet shared).
    pub async fn set_folder_password(
        &mut self,
        path: &str,
        password: &str,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let entry = self.resolve_now(&norm).await?;
        if !entry.is_dir {
            return Err(ProviderError::InvalidPath(
                "Path is not a folder".to_string(),
            ));
        }
        let token = entry.fld_token.ok_or_else(|| {
            ProviderError::ServerError(
                "Folder token unavailable: enable folder sharing first".to_string(),
            )
        })?;
        let url = self.api_url_with(
            "folder/set_password",
            &[("fld_token", &token), ("fld_password", password)],
        );
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await
    }

    /// Configure folder settings: filedrop (others can upload) and public visibility.
    pub async fn set_folder_settings(
        &mut self,
        path: &str,
        filedrop: bool,
        is_public: bool,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let fld_id = self.destination_id(&norm).await?;
        let fd = if filedrop { "1" } else { "0" };
        let pub_ = if is_public { "1" } else { "0" };
        let url = self.api_url_with(
            "folder/setting",
            &[
                ("fld_id", &fld_id.to_string()),
                ("filedrop", fd),
                ("fld_public", pub_),
            ],
        );
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await
    }

    /// List all deleted files (trash).
    /// Purge the trashed file with `code`, only if the trash lists it under
    /// the name of `norm`. Ok(false) when it is not there (restored, purged
    /// elsewhere, or another file).
    async fn purge_trashed(&mut self, norm: &str, code: &str) -> Result<bool, ProviderError> {
        let basename = norm.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let deleted = self.list_deleted_files().await?;
        let listed = deleted
            .iter()
            .any(|e| e.file_code.as_deref() == Some(code) && e.name.as_deref() == Some(basename));
        if !listed {
            return Ok(false);
        }
        self.permanent_delete_file(code).await?;
        Ok(true)
    }

    /// The files in the FileLu trash (`files/deleted`), with their deletion time
    /// as a UTC instant and their age in seconds whichever field FileLu sent it in.
    pub async fn list_deleted_files(&mut self) -> Result<Vec<DeletedFileEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let url = self.api_url("files/deleted");
        let resp = self.get_with_retry(&url).await?;
        let mut entries = Self::parse_api::<Vec<DeletedFileEntry>>(resp).await?;
        for entry in &mut entries {
            entry.deleted_ago_sec = entry.deleted_ago_sec.or(entry.deleted_ago_hours_as_secs);
        }
        Ok(entries)
    }

    /// Restore a file from trash by file_code.
    pub async fn restore_deleted_file(&mut self, file_code: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let url = self.api_url_with(
            "file/restore",
            &[("file_code", file_code), ("restore", "1")],
        );
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await
    }

    /// Upload a file from a remote URL into the given destination folder.
    /// Returns the file_code of the newly created file.
    pub async fn remote_url_upload(
        &mut self,
        remote_url: &str,
        dest_path: &str,
    ) -> Result<String, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(dest_path);
        let fld_id = self.destination_id(&norm).await?;
        // FileLu names the file, usually after the end of the address. That
        // part can be a token, so the error does not repeat it.
        let expected = reqwest::Url::parse(remote_url).ok().and_then(|url| {
            let last = url.path_segments()?.next_back()?;
            Some(urlencoding::decode(last).ok()?.into_owned())
        });
        if let Some(name) = expected {
            let there = self.list_folder(fld_id).await?;
            if there.refuse_a_folder_named(&name, &norm).is_err() {
                return Err(ProviderError::InvalidPath(format!(
                    "{norm} holds a folder with the name this address gives the file: a file \
                     cannot take its name"
                )));
            }
        }
        // URL-encode the remote URL ourselves via api_url_with
        let url = self.api_url_with(
            "upload/url",
            &[("url", remote_url), ("fld_id", &fld_id.to_string())],
        );
        let resp = self.get_after_refusal(&url).await?;
        if !resp.status().is_success() {
            return Err(ProviderError::ServerError(format!(
                "HTTP {}: FileLu remote upload refused",
                resp.status()
            )));
        }
        // Response is an array: [{"file_code":"..."}]
        let text = resp.text().await.map_http_err(|e| {
            ProviderError::NetworkError(format!(
                "remote_url_upload read failed: {}",
                e.without_url()
            ))
        })?;
        #[derive(Deserialize)]
        struct RemoteUploadEntry {
            file_code: Option<String>,
        }
        let entries: Vec<RemoteUploadEntry> = serde_json::from_str(&text).map_err(|e| {
            ProviderError::ParseError(format!(
                "remote_url_upload returned invalid JSON at line {}, column {}",
                e.line(),
                e.column()
            ))
        })?;
        let code = entries
            .into_iter()
            .next()
            .and_then(|e| e.file_code)
            .filter(|code| !code.trim().is_empty())
            .ok_or_else(|| {
                ProviderError::ServerError("FileLu remote upload returned no file code".into())
            })?;
        self.invalidate_cache_under(&norm);
        Ok(code)
    }

    /// Permanently delete a file from trash.
    /// API: file/permanent_delete?key=xxx&file_code=xxx
    pub async fn permanent_delete_file(&mut self, file_code: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let url = self.api_url_with("file/permanent_delete", &[("file_code", file_code)]);
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await
    }

    /// Permanently delete every file in the trash, one by one: FileLu has no
    /// call that empties it at once. Returns how many files went and how many
    /// rows were left because they carry no file code (or a blank one), which
    /// cannot be deleted and is never sent as an empty `file_code`. The first
    /// failure stops it and comes back with how many went before it, so a
    /// caller can say how far it got.
    pub async fn empty_trash(&mut self) -> Result<TrashEmptied, (usize, ProviderError)> {
        let entries = self.list_deleted_files().await.map_err(|e| (0, e))?;
        let total = entries.len();
        let codes: Vec<String> = entries
            .into_iter()
            .filter_map(|entry| entry.file_code)
            .filter(|code| !code.trim().is_empty())
            .collect();
        for (emptied, code) in codes.iter().enumerate() {
            self.permanent_delete_file(code)
                .await
                .map_err(|e| (emptied, e))?;
        }
        Ok(TrashEmptied {
            deleted: codes.len(),
            left_without_code: total - codes.len(),
        })
    }
}

// ─── StorageProvider Trait ───────────────────────────────────────────────

#[async_trait]
impl StorageProvider for FileLuProvider {
    fn account_email(&self) -> Option<String> {
        self.connected
            .then(|| self.authenticated_account.clone())
            .flatten()
    }

    fn durable_account_identity(&self) -> Option<String> {
        self.account_email()
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::FileLu
    }

    fn display_name(&self) -> String {
        "FileLu".to_string()
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.authenticated_account = None;
        self.resume_account = uuid::Uuid::new_v4().to_string();
        self.current_path = "/".to_string();
        self.current_fld_id = 0;
        self.path_cache.clear();
        self.trashed_codes.clear();
        filelu_log("Connecting via API key…");
        let url = self.api_url("account/info");
        let resp = self.get_with_retry(&url).await?;
        let info = Self::parse_api::<AccountInfo>(resp).await?;

        self.authenticated_account = info.email.clone().filter(|email| !email.trim().is_empty());
        if let Some(email) = self.authenticated_account.as_deref() {
            self.resume_account = email.to_string();
        }
        let email = info.email.unwrap_or_else(|| "FileLu user".to_string());
        filelu_log(&format!("Connected as {}", email));
        self.connected = true;

        if let Some(ref init) = self.config.initial_path.clone() {
            if !init.is_empty() && init != "/" {
                match self.resolve_fld_id(init).await {
                    Ok(fld_id) => {
                        self.current_path = Self::normalize_path(init);
                        self.current_fld_id = fld_id;
                    }
                    Err(e) => {
                        let _ = self.disconnect().await;
                        self.authenticated_account = None;
                        return Err(super::start_folder_error(init, e));
                    }
                }
            }
        }

        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.path_cache.clear();
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let folder = self.resolve_folder(&norm).await?;
        self.populate_cache_for_mode(&norm, folder.fld_id, false, None, true, folder.read_at)
            .await
    }

    async fn list_for_display(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let folder = self.resolve_folder(&norm).await?;
        self.populate_cache_for_mode(&norm, folder.fld_id, true, None, false, folder.read_at)
            .await
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let fld_id = self.resolve_fld_id(&norm).await?;
        self.current_path = norm;
        self.current_fld_id = fld_id;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path == "/" {
            return Ok(());
        }
        let parent = match self.current_path.rfind('/') {
            Some(0) => "/".to_string(),
            Some(idx) => self.current_path[..idx].to_string(),
            None => "/".to_string(),
        };
        let fld_id = self.resolve_fld_id(&parent).await?;
        self.current_path = parent;
        self.current_fld_id = fld_id;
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
        let norm = self.resolve_path(remote_path);
        let direct_url = self.direct_url(&norm).await?;
        self.fetch_to_file(&direct_url, local_path, on_progress)
            .await
    }

    /// FileLu keeps earlier versions of a file (10 for 30 days by default),
    /// reachable through the undocumented `file/versions` family measured on
    /// 2026-11-01.
    fn supports_versions(&self) -> bool {
        true
    }

    fn supports_version_delete(&self) -> bool {
        true
    }

    /// The earlier versions, newest first; the current content is the file
    /// itself and is not listed.
    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        let (_, entry, versions) = self.versions_of(path).await?;
        Ok(versions_in_dialog_order(versions, &entry))
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        // The current row is the file by its code: the one listed
        // (`CODE:current`) or, bare, the one at the path now; a file that
        // took the path since is refused, never saved under the listed name.
        let (bound_to, label) = match version_id.split_once(':') {
            Some((code, label)) => (Some(code), label),
            None => (None, version_id),
        };
        if label == super::CURRENT_VERSION_ID {
            let norm = self.resolve_path(path);
            let entry = self.resolve_path_entry_with(&norm, false, false).await?;
            if entry.is_dir || entry.file_code.is_empty() {
                return Err(ProviderError::InvalidPath(format!(
                    "{norm} is not a file: only files have versions"
                )));
            }
            if bound_to.is_some_and(|code| code != entry.file_code) {
                return Err(ProviderError::NotFound(format!(
                    "{norm} is now another file than the one its versions were listed from: \
                     list its versions again"
                )));
            }
            let url = self.direct_url_by_code(&entry.file_code).await?;
            return self.fetch_to_file(&url, local_path, None).await;
        }
        self.version_of(path, version_id).await?;
        let url = self.direct_url_by_code(version_id).await?;
        self.fetch_to_file(&url, local_path, None).await
    }

    /// The version becomes the current file, under its own file code, and the
    /// content it replaces becomes a version.
    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if version_id == super::CURRENT_VERSION_ID
            || version_id.ends_with(&format!(":{}", super::CURRENT_VERSION_ID))
        {
            return Err(ProviderError::NotSupported(
                "This is the current version: it is the file itself".into(),
            ));
        }
        let selected = super::refuse_a_restore_that_changes_nothing(self, path, version_id).await?;
        let (norm, entry) = self.version_of(path, version_id).await?;
        let url = self.api_url_with(
            "file/version_restore",
            &[
                ("file_code", &entry.file_code),
                ("version_code", version_id),
            ],
        );
        // version_restore changes the current file. A 503 can arrive after the
        // commit, so a replay would report failure for a restore that finished.
        let resp = self.get_after_refusal(&url).await;
        // The file's code changes on success; the cache would keep the old one.
        self.path_cache.remove(&norm);
        let resp = resp?;
        if let Some(unknown) =
            super::gateway_left_unknown(resp.status(), &format!("the restore of {path}"))
        {
            return Err(unknown);
        }
        Self::ensure_api_ok(resp).await?;
        // FileLu promotes the version under its own code: the file at the
        // path must then be that code, not only a file of the same size.
        let made = Some(super::bind_version_to_file(
            version_id,
            super::CURRENT_VERSION_ID,
        ));
        let preflight = Some(selected.made_current(made));
        let confirmed = super::confirm_version_restored(self, path, preflight.as_ref()).await;
        // The check listed the file again: no code it cached outlives the
        // restore either.
        self.path_cache.remove(&norm);
        confirmed
    }

    /// Deletes one earlier version for good. The endpoint is undocumented and
    /// takes the code alone, so the versions are read again to confirm the
    /// deletion rather than trusting the OK.
    async fn delete_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if version_id == super::CURRENT_VERSION_ID
            || version_id.ends_with(&format!(":{}", super::CURRENT_VERSION_ID))
        {
            return Err(ProviderError::NotSupported(
                "This is the current version: it is the file itself".into(),
            ));
        }
        self.version_of(path, version_id).await?;
        let url = self.api_url_with("file/version_delete", &[("version_code", version_id)]);
        // Same contract as restore: the GET deletes a version, so a 503 is
        // returned once instead of being sent again.
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await?;
        let accepted = |detail: String| {
            ProviderError::ServerError(format!(
                "FileLu accepted the deletion of version {version_id} of {path}, but {detail}"
            ))
        };
        let (norm, _, left) = self
            .fetch_versions(path)
            .await
            .map_err(|e| accepted(format!("the check that it is gone failed: {e}")))?;
        let Some(left) = left else {
            return Err(accepted(
                "its answer to the check that it is gone lists no versions at all".to_string(),
            ));
        };
        if left.iter().any(|v| v.code.as_deref() == Some(version_id)) {
            return Err(ProviderError::ServerError(format!(
                "FileLu accepted the deletion of version {version_id} of {norm}, but still lists it"
            )));
        }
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
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(remote_path);
        let direct_url = self.direct_url(&norm).await?;

        // FileLu CDN URLs don't need auth headers
        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "filelu",
                // Not the base of 4.3.1 and earlier, which fetched by path: a
                // part they left may come from the folder's twin.
                &self.api_base(API_BASE),
                &self.resume_account,
                &norm,
            ),
            |range_header| {
                let mut req = self.client.get(&direct_url);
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
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(remote_path);
        let direct_url = self.direct_url(&norm).await?;

        let resp = Self::download_response(self.get_with_retry(&direct_url).await?).await?;

        if let Some(cl) = resp.content_length() {
            if cl > super::MAX_DOWNLOAD_TO_BYTES {
                return Err(ProviderError::TransferFailed(format!(
                    "File too large ({:.1} MB) for in-memory download",
                    cl as f64 / 1_048_576.0
                )));
            }
        }

        resp.bytes().await.map(|b| b.to_vec()).map_http_err(|e| {
            ProviderError::TransferFailed(format!(
                "Download failed: {}",
                redact_key(&e.to_string())
            ))
        })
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

        let norm = self.resolve_path(remote_path);
        let (dest_dir, filename) = match norm.rfind('/') {
            Some(0) => ("/".to_string(), norm[1..].to_string()),
            Some(idx) => (norm[..idx].to_string(), norm[idx + 1..].to_string()),
            None => ("/".to_string(), norm.clone()),
        };
        if filename.is_empty() {
            return Err(ProviderError::InvalidPath(
                "Upload path must include filename".to_string(),
            ));
        }
        if let Some(refusal) = filelu_name_refusal(&filename, NameOp::Upload) {
            return Err(ProviderError::InvalidPath(refusal));
        }

        let fld_id = self.destination_id(&dest_dir).await?;

        // The file this upload replaces, if any. A folder that keeps versions
        // (the default since 2026) turns a same-name upload into a new version
        // of that file, so it is not removed first: removing it sent the old
        // content to the trash instead of the versions, and left the name
        // empty while the upload ran. Whether it is still listed afterwards
        // decides (see below). A listing that fails or is incomplete stops the
        // upload: going on could leave a second file with the name.
        let before = self.list_folder(fld_id).await?.require_complete()?;
        before.refuse_a_folder_named(&filename, &norm)?;
        let mut replaced = before
            .files
            .iter()
            .filter(|f| f.name.as_deref() == Some(filename.as_str()));
        let replaced_code = replaced.next().and_then(|f| f.file_code.clone());
        if replaced.next().is_some() {
            return Err(Self::several_items_at(&norm));
        }

        // Step 1: Get upload server
        // FileLu response: { status, sess_id, result: "<upload_url>", msg }
        // sess_id is at root (NOT inside result), result is a plain URL string.
        let server_url = self.api_url_with("upload/server", &[("fld_id", &fld_id.to_string())]);
        // This only obtains an upload endpoint; no stored file is created.
        let resp = self.get_with_retry(&server_url).await?;
        let text = resp.text().await.map_http_err(|e| {
            ProviderError::NetworkError(format!(
                "Failed to read upload server response: {}",
                redact_key(&e.to_string())
            ))
        })?;
        let server_info: UploadServerResponse = serde_json::from_str(&text).map_err(|e| {
            ProviderError::ParseError(format!(
                "Upload server JSON error: {:?} at line {}, column {} (an answer of {} bytes, not shown)",
                e.classify(),
                e.line(),
                e.column(),
                text.len()
            ))
        })?;
        if let Some(s) = server_info.status {
            if s != 200 {
                // The status only, as `parse_api` does: `msg` is server text
                // that can quote the request, a bare API key included.
                return Err(ProviderError::ServerError(match server_info.msg {
                    Some(m) => format!(
                        "Upload server error {s} (a message of {} bytes, not shown)",
                        m.len()
                    ),
                    None => format!("Upload server error {s}"),
                }));
            }
        }
        let sess_id = server_info.sess_id.ok_or_else(|| {
            ProviderError::TransferFailed("Upload server returned no session ID".to_string())
        })?;
        let upload_url = server_info.result.ok_or_else(|| {
            ProviderError::TransferFailed("Upload server returned no URL".to_string())
        })?;

        // Step 2: Stream file: avoid reading entire file into memory (OOM on large files)
        let total_size = tokio::fs::metadata(local_path)
            .await
            .map_err(ProviderError::IoError)?
            .len();

        // The bytes are reported as they go out; 100 percent waits for the
        // file code and, below the root, the folder move (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(on_progress, total_size);
        progress.start();

        // An unreadable file fails here with its own IO error, before a
        // request is built around it.
        tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        // Step 3: Upload via multipart with a streaming body. The request is
        // built again for every attempt over a freshly opened file, so a
        // retry after an explicit 429 refusal sends the whole file again,
        // and the bar holds where the failed attempt stopped until the new
        // one passes it.
        let local = Path::new(local_path);
        let resp = send_with_retry_replayable(
            &self.client,
            || {
                let part = multipart::Part::stream_with_length(
                    progress.reopened_file_body(local),
                    total_size,
                )
                .file_name(filename.clone())
                .mime_str("application/octet-stream")
                .expect("a constant, valid MIME type");
                // `to_folder` places the file. The upload server does not read
                // `fld_id`: a file sent with it landed in the root and was
                // moved afterwards, and in the root it became a new version of
                // a same-name file there, which then left the root with it.
                let form = multipart::Form::new()
                    .text("sess_id", sess_id.clone())
                    .text("utype", "prem")
                    .text("to_folder", fld_id.to_string())
                    .part("file_0", part);
                self.client.post(&upload_url).multipart(form)
            },
            &HttpRetryConfig::default(),
        )
        .await
        .map_http_err(|e| {
            ProviderError::TransferFailed(format!("Upload failed: {}", redact_key(&e.to_string())))
        })?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "Upload HTTP error: {}",
                body
            )));
        }

        let upload_body = resp.text().await.map_http_err(|e| {
            ProviderError::TransferFailed(format!(
                "Failed to read upload response: {}",
                redact_key(&e.to_string())
            ))
        })?;
        let upload_results: Vec<UploadResultEntry> =
            serde_json::from_str(&upload_body).map_err(|e| {
                ProviderError::ParseError(format!(
                    "Upload result JSON error: {:?} at line {}, column {} (an answer of {} bytes, not shown)",
                    e.classify(),
                    e.line(),
                    e.column(),
                    upload_body.len()
                ))
            })?;
        let uploaded_file_code = upload_results
            .into_iter()
            .find(|entry| {
                entry
                    .file_status
                    .as_deref()
                    .map(|s| s.eq_ignore_ascii_case("OK"))
                    .unwrap_or(true)
                    && entry
                        .file_code
                        .as_ref()
                        .map(|c| !c.is_empty())
                        .unwrap_or(false)
            })
            .and_then(|entry| entry.file_code)
            .ok_or_else(|| {
                ProviderError::TransferFailed(
                    "Upload completed but file_code was not returned".to_string(),
                )
            })?;

        self.invalidate_cache_under(&dest_dir);
        // The file is stored: a Stop does not keep it from its name.
        super::copy_stop::finish_anyway(self.settle_upload(
            &dest_dir,
            fld_id,
            &filename,
            &uploaded_file_code,
            replaced_code,
            &before,
        ))
        .await?;

        progress.complete();
        filelu_log(&format!("Uploaded: {}", filename));
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);

        // Check if folder already exists: FileLu creates duplicates on every mkdir call.
        // Only an answer about the name lets the create go ahead: a lookup that
        // failed (timeout, server) would turn the create into a duplicate.
        match self.destination_id(&norm).await {
            Ok(_) => return Ok(()), // Already exists, skip creation
            Err(ProviderError::NotFound(_)) => {}
            // Also when a file has the name: FileLu would keep both.
            Err(e) => return Err(e),
        }

        let (parent_path, folder_name) = match norm.rfind('/') {
            Some(0) => ("/".to_string(), norm[1..].to_string()),
            Some(idx) => (norm[..idx].to_string(), norm[idx + 1..].to_string()),
            None => ("/".to_string(), norm.clone()),
        };
        if folder_name.is_empty() {
            return Err(ProviderError::InvalidPath(
                "Folder name cannot be empty".to_string(),
            ));
        }
        if let Some(refusal) = filelu_name_refusal(&folder_name, NameOp::FolderCreate) {
            return Err(ProviderError::InvalidPath(refusal));
        }

        let parent_fld_id = self.resolve_fld_id(&parent_path).await?;
        let url = self.api_url_with(
            "folder/create",
            &[
                ("parent_id", &parent_fld_id.to_string()),
                ("name", &folder_name),
            ],
        );
        let resp = self.get_after_refusal(&url).await?;
        let result = Self::parse_api::<FolderCreateResult>(resp).await?;
        let new_fld_id = result
            .fld_id
            .ok_or_else(|| ProviderError::ServerError("mkdir: no fld_id returned".to_string()))?;

        self.cache_insert(
            norm,
            CacheEntry {
                is_dir: true,
                fld_id: new_fld_id,
                fld_token: None,
                file_code: String::new(),
                size: 0,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            },
        );
        self.invalidate_cache_under(&parent_path);
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let entry = self.resolve_now(&norm).await?;
        self.remove_at(&norm, &entry).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here. The
        // folder removed is the one that listed empty, by its id: the path can
        // name another one by then.
        let norm = self.resolve_path(path);
        let entry = self.resolve_now(&norm).await?;
        if !entry.is_dir {
            return Err(ProviderError::InvalidPath(format!(
                "Not a directory: {path}"
            )));
        }
        let content = self.list_folder(entry.fld_id).await?;
        let held = content.files.len() + content.folders.len();
        if held > 0 {
            return Err(super::directory_not_empty(path, held));
        }
        content.require_complete()?;
        self.remove_at(&norm, &entry).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.delete(path).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // FileLu: `files/deleted` lists trashed FILES by name and file code
        // only, with no folder, so a name never says which trashed file it is:
        // the only `a.txt` in the trash can come from another folder. Only the
        // file code recorded when this session trashed the path is purged;
        // without one nothing is. Folders fall back to Ok(false): the API has
        // no `folder/permanent_delete`.
        let norm = self.resolve_path(path);
        let Some(code) = self.trashed_codes.get(&norm).cloned() else {
            return Ok(false);
        };
        let purged = self.purge_trashed(&norm, &code).await?;
        // Purged, or no longer in the trash (restored, or purged elsewhere):
        // either way the record names nothing now.
        self.trashed_codes.remove(&norm);
        Ok(purged)
    }

    /// The file code of each live file, taken before it is deleted, so that
    /// the purge afterwards can name exactly that trashed file. A folder or a
    /// path that is not there has none.
    async fn capture_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let norm = self.resolve_path(path);
            out.push(match self.resolve_now(&norm).await {
                Ok(entry) if !entry.is_dir && !entry.file_code.is_empty() => {
                    Ok(Some(entry.file_code))
                }
                Ok(_) | Err(ProviderError::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            });
        }
        out
    }

    /// With an identity, purges the trashed file with that code and the
    /// path's name, and nothing else.
    async fn delete_permanent_with_identity(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        let Some(code) = identity else {
            return self.delete_permanent(path).await;
        };
        let norm = self.resolve_path(path);
        let purged = self.purge_trashed(&norm, code).await?;
        self.trashed_codes.remove(&norm);
        Ok(purged)
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            self.connect().await?;
        }
        let norm_from = self.resolve_path(from);
        let norm_to = self.resolve_path(to);
        let new_name = norm_to.rsplit('/').next().unwrap_or("").to_string();
        if new_name.is_empty() {
            return Err(ProviderError::InvalidPath(
                "New name cannot be empty".to_string(),
            ));
        }

        let from_parent = norm_from
            .rfind('/')
            .map(|i| {
                if i == 0 {
                    "/".to_string()
                } else {
                    norm_from[..i].to_string()
                }
            })
            .unwrap_or_else(|| "/".to_string());
        let to_parent = norm_to
            .rfind('/')
            .map(|i| {
                if i == 0 {
                    "/".to_string()
                } else {
                    norm_to[..i].to_string()
                }
            })
            .unwrap_or_else(|| "/".to_string());

        let entry = self.resolve_now(&norm_from).await?;
        let renames_a_file =
            !entry.is_dir && norm_from.rsplit('/').next() != Some(new_name.as_str());
        if renames_a_file {
            if let Some(refusal) = filelu_name_refusal(&new_name, NameOp::FileRename) {
                return Err(ProviderError::InvalidPath(refusal));
            }
        }

        // The trait promises no overwrite, and FileLu puts a second item with
        // the same name next to the first (found live on 2026-09-25: a file
        // moved onto an existing name left two `a.txt` in the folder).
        if norm_to == norm_from {
            return Ok(());
        }
        if self.path_is_taken(&norm_to).await? {
            return Err(ProviderError::AlreadyExists(to.to_string()));
        }

        let outcome = self
            .relocate(&entry, &norm_from, &norm_to, &from_parent, &to_parent)
            .await;

        // Also after a failure: a step that went through has changed paths.
        self.path_cache.remove(&norm_from);
        self.invalidate_cache_under(&norm_from);
        self.invalidate_cache_under(&from_parent);
        self.invalidate_cache_under(&to_parent);
        outcome
    }

    /// FileLu has no move that overwrites, and keeps two items with one name
    /// side by side, so a replace renames the item at `to` aside, puts `from`
    /// in its place, and only then deletes the one set aside; if the move
    /// fails the item set aside gets its name back.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            self.connect().await?;
        }
        let norm_from = self.resolve_path(from);
        let norm_to = self.resolve_path(to);
        if norm_from == norm_to {
            return Ok(());
        }
        let occupant = match self.resolve_path_entry_mode(&norm_to, true).await {
            Ok(occupant) => occupant,
            Err(ProviderError::NotFound(_)) => return self.rename(from, to).await,
            Err(e) => return Err(e),
        };
        self.refuse_shared(&norm_to)?;
        // The source must be there before anything changes.
        let source = self.resolve_now(&norm_from).await?;
        super::refuse_replace_across_types(to, source.is_dir, occupant.is_dir)?;
        let (to_parent, to_name) = match norm_to.rsplit_once('/') {
            Some(("", name)) => ("/".to_string(), name.to_string()),
            Some((parent, name)) => (parent.to_string(), name.to_string()),
            None => ("/".to_string(), norm_to.clone()),
        };
        // A file occupant is renamed by FileLu's file rename twice, aside under
        // a name that embeds `to_name` and back to `to_name` if the move fails,
        // so a name that rename would change is refused before either step:
        // checked only inside `rename`, it left the occupant under the changed
        // name.
        if !occupant.is_dir {
            if let Some(refusal) = filelu_name_refusal(&to_name, NameOp::FileRename) {
                return Err(ProviderError::InvalidPath(refusal));
            }
        }
        let aside = super::set_aside_name(&to_name);
        let aside_path = format!("{}/{aside}", to_parent.trim_end_matches('/'));

        self.rename_entry(&occupant, &norm_to, &aside).await?;
        // The cache still maps `to` to the item just set aside.
        self.path_cache.remove(&norm_to);
        self.invalidate_cache_under(&norm_to);
        if let Err(e) = self.rename(from, to).await {
            let restored = self.rename_entry(&occupant, &aside_path, &to_name).await;
            self.invalidate_cache_under(&to_parent);
            return Err(super::set_aside_move_failed(to, &aside_path, e, restored));
        }
        if let Err(e) = self.remove_entry(&occupant).await {
            super::report_set_aside_leftover(to, &aside_path, &e);
        }
        Ok(())
    }

    /// No: FileLu can neither overwrite on a move nor give a file new
    /// content in place, so a replace sets the old item aside and the name is
    /// empty for a moment. Callers that need atomicity (CLI `edit`, MCP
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
        let norm = self.resolve_path(path);

        if norm == "/" {
            return Ok(RemoteEntry::directory("/".to_string(), "/".to_string()));
        }

        let entry = self.resolve_path_entry(&norm).await?;
        let name = norm.rsplit('/').next().unwrap_or("").to_string();

        if entry.is_dir {
            Ok(RemoteEntry {
                name,
                path: norm,
                is_dir: true,
                size: 0,
                modified: entry.modified,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: None,
                metadata: HashMap::new(),
            })
        } else {
            let mime = Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|ext| mime_from_ext(ext).to_string());
            let mut metadata = HashMap::new();
            if let Some(h) = entry.hash {
                metadata.insert("content_hash".to_string(), h);
            }
            Ok(RemoteEntry {
                name,
                path: norm,
                is_dir: false,
                size: entry.size,
                modified: entry.modified,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: mime,
                metadata,
            })
        }
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        Ok(self.stat(path).await?.size)
    }

    /// MD5 from the `hash` FileLu publishes for every file: no download.
    fn supports_checksum(&self) -> bool {
        true
    }

    /// `md5` read out of the listed `hash` (see [`md5_from_filelu_hash`]).
    /// A hash in any other shape yields an empty map rather than a guess, so
    /// a comparison falls back to size and time instead of failing on a
    /// digest that is not one.
    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let entry = self.resolve_path_entry(&norm).await?;
        if entry.is_dir {
            return Err(ProviderError::InvalidPath(format!(
                "{} is a folder and has no checksum",
                norm
            )));
        }
        let mut out = HashMap::new();
        if let Some(md5) = entry
            .hash
            .as_deref()
            .and_then(|h| md5_from_filelu_hash(h, &[entry.fld_id, entry.size]))
        {
            out.insert("md5".to_string(), md5);
        }
        Ok(out)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        if self.connected {
            let url = self.api_url("account/info");
            let _ = self.get_with_retry(&url).await?;
        }
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let url = self.api_url("account/info");
        let resp = self.get_with_retry(&url).await?;
        let info = Self::parse_api::<AccountInfo>(resp).await?;

        // FileLu API returns storage values already in GB
        let used = info.storage_used.unwrap_or(0);
        let left = info.storage_left.unwrap_or(0);
        let total = used + left;

        Ok(format!(
            "FileLu | {} | Used: {} GB / {} GB",
            info.email.unwrap_or_else(|| "user".to_string()),
            used,
            total
        ))
    }

    fn supports_share_links(&self) -> bool {
        true
    }

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        let _ = &options;
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm = self.resolve_path(path);
        let file_code = self.file_code_now(&norm).await?;

        // Make file public (only_me=0) and return the canonical FileLu link
        let url = self.api_url_with(
            "file/only_me",
            &[("file_code", &file_code), ("only_me", "0")],
        );
        let resp = self.get_after_refusal(&url).await?;
        Self::ensure_api_ok(resp).await?;
        Ok(ShareLinkResult {
            url: format!("https://filelu.com/{}", file_code),
            password: None,
            expires_at: None,
        })
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let url = self.api_url("account/info");
        let resp = self.get_with_retry(&url).await?;
        let info = Self::parse_api::<AccountInfo>(resp).await?;

        // FileLu API returns storage values in GB; convert to bytes for StorageInfo
        let used = info.storage_used.unwrap_or(0).saturating_mul(1_073_741_824);
        let free = info.storage_left.unwrap_or(0).saturating_mul(1_073_741_824);
        Ok(StorageInfo {
            used,
            free,
            total: used + free,
            versioning_bytes: None,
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
        // working. The real `file/clone` + `file/set_folder` + `file/rename`
        // pipeline lives on `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let norm_from = self.resolve_path(from);
        let norm_to = self.resolve_path(to);
        let (dest_dir, dest_name) = match norm_to.rfind('/') {
            Some(0) => ("/".to_string(), norm_to[1..].to_string()),
            Some(idx) => (norm_to[..idx].to_string(), norm_to[idx + 1..].to_string()),
            None => ("/".to_string(), norm_to.clone()),
        };
        // A copy under another name is renamed by FileLu's file rename, which
        // would store some characters changed: refused before the clone exists.
        let src_name = norm_from.rsplit('/').next().unwrap_or("");
        if !dest_name.is_empty() && dest_name != src_name {
            if let Some(refusal) = filelu_name_refusal(&dest_name, NameOp::FileRename) {
                return Err(ProviderError::InvalidPath(refusal));
            }
        }

        // Resolve both paths before cloning: a failed destination lookup must
        // not leave a new copy next to the source.
        let file_code = self.resolve_file_code(&norm_from).await?;
        let dest_fld_id = self.destination_id(&dest_dir).await?;
        let there = self.list_folder(dest_fld_id).await?;
        there.refuse_a_folder_named(&dest_name, &norm_to)?;
        let fld_id_str = dest_fld_id.to_string();
        // Step 1: Clone the file (creates copy in same folder)
        let clone_url = self.api_url_with("file/clone", &[("file_code", &file_code)]);
        super::copy_stop::stop_if_requested()?;
        let resp = self.get_after_refusal(&clone_url).await?;
        // Object `result.filecode` or the first element of a result array.
        // HTTP success with no code is not a copy.
        let cloned = read_filelu_clone(resp).await?.code;

        // The clone exists: a Stop does not keep it from its folder and name.
        let placed = super::copy_stop::finish_anyway(async {
            let move_url = self.api_url_with(
                "file/set_folder",
                &[("file_code", &cloned), ("fld_id", &fld_id_str)],
            );
            let move_resp = self.get_with_retry(&move_url).await?;
            Self::ensure_api_ok(move_resp).await?;

            if !dest_name.is_empty() && dest_name != src_name {
                let rename_url = self.api_url_with(
                    "file/rename",
                    &[("file_code", &cloned), ("name", &dest_name)],
                );
                let rename_resp = self.get_with_retry(&rename_url).await?;
                Self::ensure_api_ok(rename_resp).await?;
            }
            Ok::<(), ProviderError>(())
        })
        .await;

        // As in `clone_file`.
        self.invalidate_cache_under(if placed.is_ok() {
            dest_dir.as_str()
        } else {
            "/"
        });
        placed.map_err(|error| Self::stray_clone(&cloned, error))
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T11): intentionally not advertised.
        //
        // FileLu's documented upload protocol is a single-shot multipart-form
        // POST against the `/upload/server`-issued URL with one `file_0` part.
        // The server does not document a chunked append/commit endpoint, and
        // the upload session cannot be resumed across multiple HTTP calls.
        //
        // The legacy `upload()` path already streams the body via
        // `tokio_util::io::ReaderStream`, so large files do not pin RAM even
        // without trait-level chunking - what's missing is per-chunk retry.
        // Adding a fake-multipart wrapper that buffered chunks in memory
        // would defeat the streaming property without adding any real
        // resumability, so we leave `supports_multipart=false` and let
        // the runner pick the legacy path.
        super::TransferOptimizationHints {
            supports_resume_download: true,
            ..Default::default()
        }
    }
}

/// A FileLu `file/clone` body that named the copy it stored.
struct FileLuClone {
    code: String,
    url: Option<String>,
}

fn clone_code_from_entry(entry: &serde_json::Value) -> Option<String> {
    entry
        .get("filecode")
        .or_else(|| entry.get("file_code"))
        .and_then(|value| value.as_str())
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
}

/// HTTP success and API status 200, plus a code from a result object or from
/// the first element of a result array. A bare array has no status, so it is
/// not an acknowledgement. The error text does not include the body.
fn filelu_clone_from_body(
    http_success: bool,
    body: &serde_json::Value,
) -> Result<FileLuClone, ProviderError> {
    if !http_success || body.get("status").and_then(|status| status.as_i64()) != Some(200) {
        return Err(ProviderError::ServerError(
            "FileLu clone was not acknowledged".into(),
        ));
    }
    let result = body.get("result");
    let code = result.and_then(|result| {
        if result.is_object() {
            clone_code_from_entry(result)
        } else {
            result
                .as_array()
                .and_then(|entries| entries.first())
                .and_then(clone_code_from_entry)
        }
    });
    let Some(code) = code else {
        return Err(ProviderError::ServerError(
            "FileLu clone response has no file code".into(),
        ));
    };
    let url = result
        .filter(|result| result.is_object())
        .and_then(|result| result.get("url"))
        .and_then(|url| url.as_str())
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    Ok(FileLuClone { code, url })
}

async fn read_filelu_clone(resp: reqwest::Response) -> Result<FileLuClone, ProviderError> {
    let http_success = resp.status().is_success();
    let text = resp.text().await.map_http_err(|error| {
        ProviderError::ParseError(format!(
            "Failed to read clone response: {}",
            error.without_url()
        ))
    })?;
    if !http_success {
        return filelu_clone_from_body(false, &serde_json::Value::Null);
    }
    let body: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
        ProviderError::ParseError(format!(
            "FileLu clone returned invalid JSON at line {}, column {}",
            error.line(),
            error.column()
        ))
    })?;
    filelu_clone_from_body(true, &body)
}

// ─── MIME helper ─────────────────────────────────────────────────────────

fn mime_from_ext(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/x-rar-compressed",
        "json" => "application/json",
        "xml" => "application/xml",
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        "ts" => "text/typescript",
        "rs" => "text/x-rust",
        "py" => "text/x-python",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
#[path = "filelu_by_id_tests.rs"]
mod by_id_tests;

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("p".to_string()),
            initial_path: None,
        });
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::FileLu,
            "/opened",
            |path| provider.resolve_path(path),
        );
    }

    /// FileLu lists only past versions; the versions dialog reads row 0 as
    /// the current one, so the file comes first, then newest first.
    #[test]
    fn filelu_versions_come_back_after_the_file_newest_first() {
        let listed: Vec<super::VersionEntry> = serde_json::from_str(
            r#"[{"code":"old1","size":7,"uploaded":"2026-11-16 10:32:35"},
                {"code":"old2","size":11,"uploaded":"2026-11-16 10:32:55"}]"#,
        )
        .expect("parse");
        let file = super::CacheEntry {
            is_dir: false,
            fld_id: 0,
            fld_token: None,
            file_code: "CUR".into(),
            size: 16,
            modified: None,
            hash: None,
            read_at: Instant::now(),
        };
        let versions = super::versions_in_dialog_order(listed, &file);
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["CUR:current", "old2", "old1"]);
        assert_eq!(versions[0].size, 16);
    }

    /// A move and a rename name the item by its id or its code, which select
    /// the same one on every attempt, so an uncertain answer is tried again.
    #[tokio::test]
    async fn a_move_or_a_rename_by_id_is_tried_again() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for mode in ["rename-file", "rename-folder", "move-file", "move-folder"] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = axum::Router::new().fallback(axum::routing::get(move || {
                let ordinal = seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    if ordinal == 0 {
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            r#"{"status":503}"#,
                        )
                    } else {
                        (axum::http::StatusCode::OK, r#"{"status":200}"#)
                    }
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = FileLuProvider::new(FileLuConfig {
                api_key: secrecy::SecretString::from("fixture-key".to_string()),
                initial_path: None,
            });
            p.connected = true;
            p.api_origin_override = Some(format!("http://{addr}"));
            let entry = CacheEntry {
                is_dir: mode.ends_with("folder"),
                fld_id: 77,
                fld_token: None,
                file_code: "ABC".into(),
                size: 0,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            };
            let result = if mode.starts_with("rename") {
                p.rename_entry(&entry, "/old", "new").await
            } else {
                p.move_entry(&entry, "/old", "/").await
            };
            server.abort();
            assert!(result.is_ok(), "{mode}: {result:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 2, "{mode}");
        }
    }

    #[tokio::test]
    async fn fixed_id_delete_recovers_from_sanitized_body_level_5xx() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for is_dir in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let recorded = calls.clone();
            let app = axum::Router::new().fallback(axum::routing::get(move || {
                let ordinal = recorded.fetch_add(1, Ordering::SeqCst);
                async move {
                    if ordinal == 0 {
                        r#"{"status":503,"msg":"untrusted-secret"}"#
                    } else {
                        r#"{"status":200}"#
                    }
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = FileLuProvider::new(FileLuConfig {
                api_key: secrecy::SecretString::from("fixture-key".to_string()),
                initial_path: None,
            });
            p.connected = true;
            p.api_origin_override = Some(format!("http://{addr}"));
            let entry = CacheEntry {
                is_dir,
                fld_id: 77,
                fld_token: None,
                file_code: "fixed-code".into(),
                size: 0,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            };
            p.remove_entry(&entry).await.unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_folder_create_committed_before_503_is_sent_once() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let created = Arc::new(AtomicUsize::new(0));
        let seen = created.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let seen = seen.clone();
            async move {
                if uri.path().ends_with("/folder/create") {
                    let ordinal = seen.fetch_add(1, Ordering::SeqCst);
                    if ordinal == 0 {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(serde_json::json!({"status":503})),
                        );
                    }
                    return (
                        axum::http::StatusCode::OK,
                        axum::Json(serde_json::json!({"status":200,"result":{"fld_id":2}})),
                    );
                }
                (
                    axum::http::StatusCode::OK,
                    axum::Json(
                        serde_json::json!({"status":200,"result":{"files":[],"folders":[],"total_files":0}}),
                    ),
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("fixture-key".to_string()),
            initial_path: None,
        });
        p.connected = true;
        p.api_origin_override = Some(format!("http://{addr}"));
        let outcome = p.mkdir("/new").await;
        server.abort();
        assert!(
            matches!(&outcome, Err(ProviderError::ServerError(message)) if message.contains("may have completed")),
            "{outcome:?}"
        );
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "the gateway error must not create a second folder"
        );
    }

    #[test]
    fn sync_account_identity_never_uses_the_random_resume_fallback() {
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("test-key".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        assert!(provider.account_email().is_none());
        provider.authenticated_account = Some("actual@example.test".into());
        assert_eq!(
            provider.account_email().as_deref(),
            Some("actual@example.test")
        );
        provider.connected = false;
        assert!(provider.account_email().is_none());
    }

    #[test]
    fn durable_account_identity_uses_the_authenticated_login_only_when_connected() {
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("test-key".to_string()),
            initial_path: None,
        });
        provider.authenticated_account = Some("actual@example.test".into());
        assert!(provider.durable_account_identity().is_none());
        provider.connected = true;
        let first = provider.durable_account_identity();
        assert_eq!(first.as_deref(), Some("actual@example.test"));
        provider.authenticated_account = Some("other@example.test".into());
        assert_ne!(provider.durable_account_identity(), first);
        provider.connected = false;
        assert!(provider.durable_account_identity().is_none());
    }

    #[tokio::test]
    async fn filelu_reconnect_never_keeps_the_previous_account() {
        use axum::response::IntoResponse;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let app = axum::Router::new().route(
            "/api/account/info",
            axum::routing::get(move || {
                let observed = observed.clone();
                async move {
                    let call = observed.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 2 {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({"status": 401})),
                        )
                            .into_response();
                    }
                    let email = if call == 1 {
                        "a@example.test"
                    } else {
                        "b@example.test"
                    };
                    axum::Json(serde_json::json!({
                        "status": 200,
                        "result": {"email": email}
                    }))
                    .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("test-key".to_string()),
            initial_path: None,
        });
        provider.api_origin_override = Some(origin);

        provider.connect().await.unwrap();
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some("a@example.test")
        );
        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.account_email().is_none());
        assert!(provider.durable_account_identity().is_none());
        assert_ne!(provider.resume_account, "a@example.test");

        provider.connect().await.unwrap();
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some("b@example.test")
        );
        assert_eq!(provider.resume_account, "b@example.test");
        server.abort();
    }

    #[test]
    fn a_name_keeps_its_leading_and_trailing_spaces() {
        // A name with a leading or trailing space is a name of its own, and a
        // name of spaces only is not the current folder.
        assert_eq!(super::FileLuProvider::normalize_path("/ a"), "/ a");
        assert_eq!(super::FileLuProvider::normalize_path("/a /b "), "/a /b ");
        let mut p = super::FileLuProvider::new(super::FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        p.current_path = "/Cloud".to_string();
        assert_eq!(p.resolve_path("   "), "/Cloud/   ");
        assert_eq!(p.resolve_path(" a"), "/Cloud/ a");
        assert_eq!(p.resolve_path("/a "), "/a ");
        // A leading backslash is the root, as normalize_path reads it.
        assert_eq!(p.resolve_path("\\docs\\a "), "/docs/a ");
        assert_eq!(p.resolve_path("sub\\a"), "/Cloud/sub/a");
    }

    struct CapFixture {
        provider: FileLuProvider,
        server: tokio::task::JoinHandle<()>,
        cap_reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        mutations: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    fn listing_rows(start: usize, count: usize) -> Vec<serde_json::Value> {
        (start..start + count)
            .map(|i| serde_json::json!({"name": format!("f{i}"), "file_code": format!("c{i}")}))
            .collect()
    }

    /// Whole folders are listed once each, without a warning, and prove that
    /// a name is absent.
    #[tokio::test]
    async fn a_listing_matches_the_folder_whatever_its_size() {
        for (files, folders) in [
            (0, 0),
            (100, 0),
            (101, 0),
            (250, 0),
            (0, 121),
            (250, 121),
            (1_000, 0),
        ] {
            for root in [true, false] {
                let (mut p, _) = provider_against(move |_, _, q| {
                    let result = if !root && q["folder_path"] == "/" {
                        serde_json::json!({"files": [], "folders": [{"name": "d", "fld_id": 7777}]})
                    } else {
                        let dirs: Vec<_> = (1..=folders)
                            .map(|i| serde_json::json!({"fld_id": i, "name": format!("d{i}")}))
                            .collect();
                        serde_json::json!({"folders": dirs, "files": listing_rows(0, files)})
                    };
                    serde_json::json!({"status": 200, "result": result}).to_string()
                })
                .await;
                let warnings = super::super::CallWarnings::default();
                let folder = if root { "/" } else { "/d" };
                let entries = warnings.scope(p.list_for_display(folder)).await.unwrap();
                let names: std::collections::HashSet<_> = entries.iter().map(|e| &e.name).collect();
                assert_eq!(names.len(), files + folders);
                assert_eq!(entries.len(), files + folders);
                assert!(warnings.take().is_empty());
                assert_eq!(p.list(folder).await.unwrap().len(), files + folders);
                assert!(!p.exists(&format!("{folder}/absent")).await.unwrap());
            }
        }
    }

    /// 250 files take two requests, also where FileLu counts another total in
    /// `file/list`. A server that caps its pages is read to the end, and a
    /// page that does not add up leaves the listing unproven.
    #[tokio::test]
    async fn pages_are_joined_and_a_page_that_does_not_add_up_is_refused() {
        use std::sync::{Arc, Mutex};
        for (case, cap, requests) in [
            ("complete", 10_000, 2),
            ("complete", 100, 6),
            ("repeat", 100, 0),
            ("overlap", 100, 0),
            ("short", 100, 0),
            ("changed", 100, 0),
            ("foreign", 100, 0),
            ("no folder id", 100, 0),
            ("no total", 10_000, 0),
        ] {
            let asked = Arc::new(Mutex::new(0));
            let seen = asked.clone();
            let (p, _) = raw_provider_against(move |_, path, q| {
                *seen.lock().unwrap() += 1;
                let page: usize = q["page"].parse().unwrap();
                let per_page = q["per_page"].parse::<usize>().unwrap().min(cap);
                let start = (page - 1) * per_page;
                let mut rows = listing_rows(start, 250_usize.saturating_sub(start).min(per_page));
                if page == 2 {
                    match case {
                        "repeat" => rows = listing_rows(0, 100),
                        "overlap" => rows[0] = listing_rows(99, 1).remove(0),
                        "short" => rows.clear(),
                        _ => (),
                    }
                }
                for row in &mut rows {
                    row["fld_id"] = serde_json::json!("5");
                    if path == "/api/file/list" {
                        row["size"] = serde_json::json!("3");
                    }
                }
                if page == 2 && case == "foreign" {
                    rows[0]["fld_id"] = serde_json::json!("9");
                }
                if case == "no folder id" {
                    rows[0].as_object_mut().unwrap().remove("fld_id");
                }
                let mut result = serde_json::json!({"files": rows, "folders": []});
                if path == "/api/file/list" {
                    // As FileLu: a total that is not the folder's.
                    result["results_total"] = serde_json::json!(723);
                } else if case != "no total" {
                    let changed = page == 2 && case == "changed";
                    result["total_files"] = serde_json::json!(if changed { 200 } else { 250 });
                }
                serde_json::json!({"status": 200, "result": result}).to_string()
            })
            .await;
            let result = p
                .list_folder_sized(5)
                .await
                .and_then(FolderListResult::require_complete);
            if case == "complete" {
                let listing = result.unwrap();
                assert_eq!(listing.files.len(), 250);
                assert!(listing.files.iter().all(|f| f.size == Some(3)));
                assert_eq!(*asked.lock().unwrap(), requests, "pages of {cap}");
            } else {
                assert!(result.is_err(), "{case}");
            }
        }
    }

    /// The two listings are two answers. A file in only one of them is read
    /// again once, both lists; then the listing is incomplete, and the file
    /// is neither left out in silence nor shown as empty.
    #[tokio::test]
    async fn a_file_in_only_one_listing_is_read_again_once() {
        use std::sync::{Arc, Mutex};
        for (missing_from, settles) in [
            ("/api/file/list", true),
            ("/api/folder/list", true),
            ("/api/file/list", false),
            ("/api/folder/list", false),
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let seen = calls.clone();
            let (p, _) = raw_provider_against(move |_, path, query| {
                // Past the end: no rows, and not one of the reads compared.
                if query.get("page").is_some_and(|page| page != "1") {
                    return r#"{"status":200,"result":{"files":[],"folders":[]}}"#.into();
                }
                let mut calls = seen.lock().unwrap();
                let first = !calls.iter().any(|c| c == path);
                calls.push(path.to_string());
                let short = path == missing_from && (first || !settles);
                let mut rows = listing_rows(0, if short { 2 } else { 3 });
                for row in &mut rows {
                    row["fld_id"] = serde_json::json!("5");
                    if path == "/api/file/list" {
                        row["size"] = serde_json::json!("3");
                    }
                }
                serde_json::json!({"status": 200, "result":
                    {"files": rows, "folders": [], "total_files": rows.len()}})
                .to_string()
            })
            .await;
            let listing = p.list_folder_sized(5).await.unwrap();
            assert_eq!(
                *calls.lock().unwrap(),
                ["/api/folder/list", "/api/file/list"].repeat(2),
                "{missing_from}"
            );
            assert_eq!(listing.truncated, !settles, "{missing_from}");
            assert!(listing.files.iter().all(|f| f.size != Some(0)));
            if settles {
                assert_eq!(listing.files.len(), 3);
            }
        }
    }

    /// In the root `file/info` gives the sizes, and a file it does not know
    /// leaves the listing incomplete: shown with a warning, never as empty.
    #[tokio::test]
    async fn a_root_file_without_a_size_warns_and_blocks_decisions() {
        let (mut p, writes) = raw_provider_against(|_, path, q| {
            if path == "/api/file/info" {
                let codes = q["file_code"].split(',');
                assert!(codes.clone().count() <= 50);
                let rows: Vec<_> = codes
                    .map(|c| match c {
                        "c60" => serde_json::json!({"filecode": c, "status": 404}),
                        _ => serde_json::json!({"filecode": c, "size": "4", "status": 200}),
                    })
                    .collect();
                return serde_json::json!({"status": 200, "result": rows}).to_string();
            }
            let mut rows = listing_rows(0, 70);
            for row in &mut rows {
                row["fld_id"] = serde_json::json!("0");
            }
            serde_json::json!({"status": 200, "result":
                {"files": rows, "folders": [], "total_files": 70}})
            .to_string()
        })
        .await;
        let warnings = super::super::CallWarnings::default();
        let entries = warnings.scope(p.list_for_display("/")).await.unwrap();
        assert_eq!(entries.len(), 69);
        assert!(entries.iter().all(|e| e.size == 4));
        assert!(warnings.take().iter().any(|w| w.contains("truncat")));
        assert!(matches!(
            p.list("/").await,
            Err(ProviderError::ParseError(_))
        ));
        assert!(p.stat("/f60").await.is_err());
        assert_eq!(p.stat("/f61").await.unwrap().size, 4);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn measured_filelu_incomplete_sync_keeps_local_orphan() {
        use crate::sync::{sync_tree_core, NoopProgressSink, SyncDirection, SyncOptions};
        let (p, writes) = provider_against(|_, _, _| {
            serde_json::json!({"status":200,"result":{
                "files":[{"name":"visible","file_code":"ok","size":1}],
                "folders":[],"total_files":2
            }})
            .to_string()
        })
        .await;
        let mut provider: Box<dyn StorageProvider> = Box::new(p);
        let local = tempfile::tempdir().unwrap();
        let hidden = local.path().join("hidden");
        std::fs::write(&hidden, b"x").unwrap();
        std::fs::write(local.path().join("visible"), b"x").unwrap();
        let options = SyncOptions {
            direction: SyncDirection::Download,
            delete_orphans: true,
            dry_run: false,
            ..Default::default()
        };
        let result = sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/",
            &options,
            &mut NoopProgressSink,
        )
        .await;
        assert!(hidden.exists());
        assert_eq!(result.deleted, 0);
        assert!(!result.errors.is_empty());
        assert!(writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrent_filelu_settlement_uses_known_codes_only() {
        for (new, old, stored, previous) in [
            (true, true, "a.dat", "a.dat"),
            (false, true, "a.dat", "a.dat"),
            (true, false, "a.dat", "a.dat"),
            (true, false, "changed.dat", "a.dat"),
            (true, true, "changed.dat", "a.dat"),
            (true, true, "a.dat", "renamed.dat"),
        ] {
            let (mut p, writes) = provider_against(move |_, path, _| {
                if path == "/api/file/remove" {
                    return r#"{"status":200}"#.into();
                }
                let mut files = listing_rows(0, 100);
                if old {
                    files[0] = serde_json::json!({"name":previous,"file_code":"OLD"});
                }
                if new {
                    files[1] = serde_json::json!({"name":stored,"file_code":"NEW"});
                }
                let mut result = serde_json::json!({"files":files,"folders":[]});
                result["total_files"] = serde_json::json!(101);
                serde_json::json!({"status":200,"result":result}).to_string()
            })
            .await;
            // No file had the name FileLu stored it under.
            let nothing = FolderListResult {
                files: Vec::new(),
                folders: Vec::new(),
                total_files: Some(0),
                truncated: false,
            };
            let warnings = crate::providers::CallWarnings::default();
            let result = warnings
                .scope(p.settle_upload("/", 0, "a.dat", "NEW", Some("OLD".into()), &nothing))
                .await;
            let calls = writes.lock().unwrap();
            if new && old && previous == "a.dat" {
                assert_eq!(calls.len(), 1);
                let changed = stored != "a.dat";
                assert!(calls[0].contains(if changed {
                    "file_code=NEW"
                } else {
                    "file_code=OLD"
                }));
                assert_eq!(result.is_err(), changed);
            } else {
                result.unwrap();
                assert!(calls.is_empty());
                assert!(!warnings.take().is_empty());
            }
        }
    }

    /// A folder replaced since it was read: its old id is refused, and the
    /// path is looked up again from the root. An id that did not change keeps
    /// its refusal.
    #[tokio::test]
    async fn a_refused_folder_id_is_looked_up_again_from_the_root() {
        for display in [false, true] {
            for current in [8, 7] {
                let (mut p, writes) = provider_against(move |_, _, q| {
                    if q["folder_path"] != "/" && q["fld_id"] == "7" {
                        return r#"{"status":403,"msg":"Folder not exist or not yours"}"#.into();
                    }
                    let result = if q["folder_path"] == "/" {
                        serde_json::json!({"folders": [{"name": "work", "fld_id": current}], "files": []})
                    } else {
                        serde_json::json!({"folders": [], "files": listing_rows(0, 3)})
                    };
                    serde_json::json!({"status": 200, "result": result}).to_string()
                })
                .await;
                let mut old = p.resolve_path_entry("/").await.unwrap();
                old.fld_id = 7;
                p.path_cache.insert("/work".into(), old.clone());
                p.path_cache.insert("/work/stale".into(), old);
                let result = if display {
                    p.list_for_display("/work").await
                } else {
                    p.list("/work").await
                };
                if current == 8 {
                    assert_eq!(result.unwrap().len(), 3);
                    assert_eq!(p.path_cache["/work"].fld_id, 8);
                    assert_eq!(p.path_cache["/work/f0"].fld_id, 8);
                } else {
                    assert!(matches!(result, Err(ProviderError::ServerError(_))));
                }
                assert!(!p.path_cache.contains_key("/work/stale"));
                assert!(writes.lock().unwrap().is_empty());
            }
        }
    }

    /// An id outlives a move, so after a minute it no longer vouches for the
    /// path it was read under.
    #[tokio::test]
    async fn an_old_folder_id_is_not_trusted_for_its_path() {
        for replacement in [None, Some(8)] {
            let (mut p, _) = provider_against(move |_, _, q| {
                let result = match q["folder_path"].as_str() {
                    "/" => {
                        let mut folders = vec![serde_json::json!({"name": "moved", "fld_id": 7})];
                        if let Some(id) = replacement {
                            folders.push(serde_json::json!({"name": "work", "fld_id": id}));
                        }
                        serde_json::json!({"files": [], "folders": folders})
                    }
                    "/moved" => serde_json::json!({"folders": [],
                        "files": [{"name": "report", "file_code": "OLD"}]}),
                    _ => serde_json::json!({"folders": [],
                        "files": [{"name": "report", "file_code": "NEW"}]}),
                };
                serde_json::json!({"status": 200, "result": result}).to_string()
            })
            .await;
            let mut cached = p.resolve_path_entry("/").await.unwrap();
            cached.fld_id = 7;
            cached.read_at = Instant::now().checked_sub(CACHE_TRUST).unwrap();
            p.path_cache.insert("/work".into(), cached.clone());
            cached.is_dir = false;
            cached.file_code = "OLD".into();
            p.path_cache.insert("/work/report".into(), cached);
            let found = p.resolve_file_code("/work/report").await;
            if replacement.is_some() {
                assert_eq!(found.unwrap(), "NEW");
            } else {
                assert!(
                    matches!(found, Err(ProviderError::NotFound(_))),
                    "{found:?}"
                );
                assert!(p.list("/work").await.is_err());
            }
        }
    }

    /// `/big` (folder id 1) holds the folder `child` and one file more than a
    /// listing reads.
    async fn cap_fixture() -> CapFixture {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let cap_reads = Arc::new(AtomicUsize::new(0));
        let seen = cap_reads.clone();
        let writes = Arc::new(AtomicUsize::new(0));
        let changed = writes.clone();
        let mutations = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mutation_seen = mutations.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let seen = seen.clone();
            let changed = changed.clone();
            let mutation_seen = mutation_seen.clone();
            async move {
                let is_folder = uri.path() == "/api/folder/list";
                if !is_folder && uri.path() != "/api/file/list" {
                    changed.fetch_add(1, Ordering::SeqCst);
                    mutation_seen.lock().unwrap().push(uri.path().to_string());
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(serde_json::json!({"status":400,"msg":"unexpected mutation"})),
                    );
                }
                let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
                let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
                let (files, folders, total) = match q["fld_id"].as_str() {
                    "0" => (vec![], serde_json::json!([{"fld_id":1,"name":"big"}]), 0),
                    "1" => {
                        seen.fetch_add(usize::from(is_folder), Ordering::SeqCst);
                        (
                            cap_rows(&q, MAX_LIST_ENTRIES + 1),
                            serde_json::json!([{"fld_id":2,"name":"child"}]),
                            MAX_LIST_ENTRIES + 1,
                        )
                    }
                    _ => (vec![], serde_json::json!([]), 0),
                };
                let mut result = serde_json::json!({"files":files});
                if is_folder {
                    result["folders"] = folders;
                    result["total_files"] = serde_json::json!(total);
                }
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({"status":200,"msg":"OK","result":result})),
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        CapFixture {
            provider,
            server,
            cap_reads,
            writes,
            mutations,
        }
    }

    async fn cache_a_capped_child(f: &mut CapFixture, display: bool) -> String {
        let target = if display {
            // The last entry remains in the bounded cache after the display
            // listing has evicted earlier entries.
            f.provider.list_for_display("/big").await.unwrap();
            "/big/file-100-99"
        } else {
            f.provider.stat("/big/file-1-0").await.unwrap();
            "/big/file-1-0"
        };
        assert!(
            f.provider.path_cache.contains_key(target),
            "must hit the cached-leaf path"
        );
        target.to_string()
    }

    #[tokio::test]
    async fn r47_strict_cache_does_not_authorize_a_destination() {
        use std::sync::atomic::Ordering;
        for display in [true, false] {
            let mut f = cap_fixture().await;
            let target = cache_a_capped_child(&mut f, display).await;
            let before = f.cap_reads.load(Ordering::SeqCst);
            let outcome = f.provider.path_is_taken(&target).await;
            assert!(
                matches!(outcome, Err(ProviderError::ParseError(_))),
                "cached prefix must not settle a strict destination: {outcome:?}"
            );
            assert!(
                f.cap_reads.load(Ordering::SeqCst) > before,
                "strict lookup must refresh the listing"
            );
            // Ordinary positive lookup retains its cache and browsing behavior.
            assert!(f.provider.stat(&target).await.is_ok());
            f.server.abort();
        }
    }

    #[tokio::test]
    async fn r47_strict_cache_upload_never_removes_a_cached_prefix_entry() {
        for display in [true, false] {
            let mut f = cap_fixture().await;
            let target = cache_a_capped_child(&mut f, display).await;
            let local = tempfile::NamedTempFile::new().unwrap();
            let outcome = f
                .provider
                .upload(local.path().to_str().unwrap(), &target, None)
                .await;
            {
                let seen_mutations = f.mutations.lock().unwrap().clone();
                assert!(
                    seen_mutations.is_empty(),
                    "strict upload sent mutations before verification: {:?}",
                    seen_mutations
                );
            }
            assert!(
                matches!(outcome, Err(ProviderError::ParseError(_))),
                "{outcome:?}"
            );
            f.server.abort();
        }
    }

    #[tokio::test]
    async fn r47_strict_cache_replace_never_sets_aside_a_cached_prefix_entry() {
        let mut f = cap_fixture().await;
        let target = cache_a_capped_child(&mut f, true).await;
        let outcome = f.provider.replace("/big/file-1-0", &target).await;
        {
            let seen_mutations = f.mutations.lock().unwrap().clone();
            assert!(
                seen_mutations.is_empty(),
                "strict replace sent mutations before verification: {:?}",
                seen_mutations
            );
        }
        assert!(
            matches!(outcome, Err(ProviderError::ParseError(_))),
            "{outcome:?}"
        );
        f.server.abort();
    }

    #[tokio::test]
    async fn r47_strict_cache_discards_names_missing_from_a_complete_refresh() {
        let (mut p, server) = r47_review_filelu_paged(true).await;
        p.list_for_display("/").await.unwrap();
        let mut stale = p.path_cache.get("/file-1-0").unwrap().clone();
        stale.file_code = "deleted-file-code".into();
        p.path_cache.insert("/gone".into(), stale.clone());
        assert!(!p.path_is_taken("/gone").await.unwrap());
        assert!(!p.path_cache.contains_key("/gone"));
        // A stale ancestor must not let a strict lookup enter a folder which
        // the complete root listing no longer contains.
        stale.is_dir = true;
        stale.fld_id = 99;
        p.path_cache.insert("/gone-dir".into(), stale.clone());
        p.path_cache.insert("/gone-dir/file-1-0".into(), stale);
        assert!(!p.path_is_taken("/gone-dir/file-1-0").await.unwrap());
        server.abort();
    }

    #[tokio::test]
    async fn r47_strict_cache_complete_listing_still_settles_destinations() {
        let (mut p, server) = r47_review_filelu_paged(true).await;
        p.list_for_display("/").await.unwrap();
        assert!(p.path_cache.contains_key("/file-1-0"));
        assert!(p.path_is_taken("/file-1-0").await.unwrap());
        assert!(!p.path_is_taken("/missing").await.unwrap());
        server.abort();
    }

    #[tokio::test]
    async fn r47_cap_positive_navigation_uses_the_capped_prefix() {
        use std::sync::atomic::Ordering;
        let mut f = cap_fixture().await;
        let outcome = f.provider.cd("/big/child").await;
        assert!(
            f.cap_reads.load(Ordering::SeqCst) > 0,
            "must reach the oversized listing"
        );
        outcome.unwrap();
        assert_eq!(f.provider.pwd().await.unwrap(), "/big/child");
        assert!(f
            .provider
            .list_for_display("/big/child")
            .await
            .unwrap()
            .is_empty());
        assert!(f.provider.exists("/big/file-1-0").await.unwrap());
        assert_eq!(f.writes.load(Ordering::SeqCst), 0);
        f.server.abort();
    }

    #[tokio::test]
    async fn r47_cap_missing_names_and_occupant_guards_stay_uncertain() {
        use std::sync::atomic::Ordering;
        let mut f = cap_fixture().await;
        assert!(matches!(
            f.provider.exists("/big/not-in-prefix").await,
            Err(ProviderError::ParseError(_))
        ));
        for taken in ["/big/not-in-prefix", "/big/child"] {
            assert!(matches!(
                f.provider.path_is_taken(taken).await,
                Err(ProviderError::ParseError(_))
            ));
        }
        assert!(matches!(
            f.provider.rename("/big/child", "/big/new-child").await,
            Err(ProviderError::ParseError(_))
        ));
        assert!(matches!(
            f.provider.list("/big").await,
            Err(ProviderError::ParseError(_))
        ));
        let local = tempfile::NamedTempFile::new().unwrap();
        assert!(matches!(
            f.provider
                .upload(local.path().to_str().unwrap(), "/big/new-file", None)
                .await,
            Err(ProviderError::ParseError(_))
        ));
        assert!(matches!(
            f.provider.replace("/big/file-1-1", "/big/file-1-0").await,
            Err(ProviderError::ParseError(_))
        ));
        assert_eq!(f.writes.load(Ordering::SeqCst), 0);
        f.server.abort();
    }

    /// The page of a folder of `total` files that the listing call `q` asks.
    fn cap_rows(q: &HashMap<String, String>, total: usize) -> Vec<serde_json::Value> {
        let (page, per_page): (usize, usize) =
            (q["page"].parse().unwrap(), q["per_page"].parse().unwrap());
        ((page - 1) * per_page..(page * per_page).min(total))
            .map(|n| {
                let (p, i) = (n / 100 + 1, n % 100);
                serde_json::json!({"name": format!("file-{p}-{i}"),
                    "file_code": format!("code-{p}-{i}"), "fld_id": q["fld_id"], "size": 1})
            })
            .collect()
    }

    async fn r47_review_filelu_paged(
        exact_cap: bool,
    ) -> (FileLuProvider, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new().fallback(axum::routing::get(
            move |uri: axum::http::Uri| async move {
                let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
                let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
                let result = if let Some(codes) = q.get("file_code") {
                    let codes = codes.split(',');
                    codes
                        .map(|code| serde_json::json!({"filecode": code, "size": 1}))
                        .collect()
                } else {
                    let total = MAX_LIST_ENTRIES + usize::from(!exact_cap);
                    serde_json::json!({"files": cap_rows(&q, total), "folders": [],
                        "total_files": total})
                };
                axum::Json(serde_json::json!({"status":200,"msg":"OK","result":result}))
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        p.connected = true;
        p.api_origin_override = Some(format!("http://{addr}"));
        (p, server)
    }

    #[tokio::test]
    async fn r47_review_filelu_lookup_survives_cache_eviction() {
        let (mut p, server) = r47_review_filelu_paged(true).await;
        // A prior browse leaves an unrelated item. Adding the complete 10k
        // siblings now evicts early names before the requested lookup uses them.
        p.path_cache.insert(
            "/unrelated".into(),
            CacheEntry {
                is_dir: true,
                fld_id: 99,
                fld_token: None,
                file_code: String::new(),
                size: 0,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            },
        );
        let result = p.exists("/file-1-0").await;
        server.abort();
        assert!(result.unwrap());
        assert!(p.path_cache.len() <= PATH_CACHE_MAX);
    }

    #[tokio::test]
    async fn r47_review_filelu_exact_cap_completes_with_confirmed_total() {
        let (p, server) = r47_review_filelu_paged(true).await;
        let listing = p.list_folder(0).await.unwrap().require_complete();
        assert_eq!(listing.unwrap().files.len(), MAX_LIST_ENTRIES);
        server.abort();
    }

    #[tokio::test]
    async fn r47_review_filelu_display_warns_but_probes_refuse_truncated_data() {
        let (mut p, server) = r47_review_filelu_paged(false).await;
        let warnings = crate::providers::CallWarnings::default();
        let result = warnings.scope(p.list_for_display("/")).await;
        let entries = result.unwrap();
        assert_eq!(entries.len(), 10_000);
        assert!(warnings
            .take()
            .iter()
            .any(|w| w.contains("FileLu") && w.contains("truncat")));
        assert!(matches!(
            p.exists("/beyond-cap").await,
            Err(ProviderError::ParseError(_))
        ));
        assert!(matches!(
            p.list("/").await,
            Err(ProviderError::ParseError(_))
        ));
        server.abort();
    }

    #[tokio::test]
    async fn probe_contract_filelu_capped_listing_cannot_prove_absence() {
        let app = axum::Router::new().fallback(axum::routing::get(|| async {
            let files: Vec<_> = (0..100).map(|i| serde_json::json!({"name":format!("file-{i}"), "file_code":format!("code-{i}"), "fld_id":"0"})).collect();
            axum::Json(serde_json::json!({"status":200,"msg":"OK","result":{"files":files,"folders":[]}}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        assert!(matches!(
            provider
                .list_folder(0)
                .await
                .and_then(FolderListResult::require_complete),
            Err(ProviderError::ParseError(_))
        ));
        let outcome = provider.exists("/beyond-cap").await;
        server.abort();
        assert!(
            matches!(outcome, Err(ProviderError::ParseError(_))),
            "{outcome:?}"
        );
    }

    use super::*;

    /// HTTP success is not an acknowledgement of a setting/share mutation.
    #[tokio::test]
    async fn setting_and_share_mutations_require_an_explicit_api_success() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for (status, body, success) in [
            (200, r#"{"status":200,"msg":"OK"}"#, true),
            (200, r#"{"status":403,"msg":"operation refused"}"#, false),
            (403, r#"{"status":403,"msg":"operation refused"}"#, false),
            (503, r#"{"status":503,"msg":"uncertain"}"#, false),
            (200, "broken acknowledgement", false),
            (200, "{}", false),
            (400, "https://filelu.example/api/file/set_password?key=fixture-key&file_password=fixture-password", false),
            (403, r#"{"status":403,"msg":"fixture-key fixture-password"}"#, false),
            (200, r#"{"status":403,"msg":"fixture-key fixture-password"}"#, false),
            (200, r#"{"status":"fixture-password","msg":"fixture-key"}"#, false),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = axum::Router::new().fallback(axum::routing::get(
                move |uri: axum::http::Uri| {
                    // The item is looked up again before its settings change.
                    let answer = if uri.path() == "/api/folder/list" {
                        (200, r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"FILE","fld_id":0}],"total_files":1,"folders":[{"name":"dir","fld_id":1,"fld_token":"folder-token"}]}}"#)
                    } else if uri.path() == "/api/file/info" {
                        (200, r#"{"status":200,"result":[{"filecode":"FILE","size":4}]}"#)
                    } else {
                        seen.fetch_add(1, Ordering::SeqCst);
                        (status, body)
                    };
                    async move { (axum::http::StatusCode::from_u16(answer.0).unwrap(), answer.1) }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = FileLuProvider::new(FileLuConfig {
                api_key: secrecy::SecretString::from("fixture-key".to_string()),
                initial_path: None,
            });
            p.connected = true;
            p.api_origin_override = Some(format!("http://{addr}"));
            for (path, is_dir) in [("/f.txt", false), ("/dir", true)] {
                p.path_cache.insert(
                    path.into(),
                    CacheEntry {
                        is_dir,
                        fld_id: 1,
                        fld_token: Some("folder-token".into()),
                        file_code: "FILE".into(),
                        size: 4,
                        modified: None,
                        hash: None,
                        read_at: Instant::now(),
                    },
                );
            }
            let outcomes = [
                p.set_file_password("/f.txt", "fixture-password").await,
                p.set_file_privacy("/f.txt", true).await,
                p.set_folder_password("/dir", "fixture-password").await,
                p.set_folder_settings("/dir", false, false).await,
                p.restore_deleted_file("FILE").await,
                p.create_share_link("/f.txt", ShareLinkOptions::default())
                    .await
                    .map(|_| ()),
            ];
            for outcome in outcomes {
                assert_eq!(
                    outcome.is_ok(),
                    success,
                    "HTTP {status},body {body}: {outcome:?}"
                );
                if let Err(error) = outcome {
                    let shown = error.to_string();
                    assert!(!shown.contains("fixture-key"), "API key reflected in {shown}");
                    assert!(!shown.contains("fixture-password"), "password reflected in {shown}");
                }
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                6,
                "no replay of a refused/uncertain mutation"
            );
            server.abort();
        }
    }

    /// FileLu's answer to a lookup at `uri` (either listing by folder id, or
    /// `file/info`) in an account that holds `tree`: each path with the
    /// folder id or the file code it has.
    fn tree_fixture_listing(tree: &[(String, String)], uri: &axum::http::Uri) -> serde_json::Value {
        use serde_json::json;
        let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        if let Some(codes) = query.get("file_code") {
            let rows: Vec<_> = codes
                .split(',')
                .map(|code| json!({"filecode": code, "size": 1}))
                .collect();
            return json!({"status": 200, "msg": "OK", "result": rows});
        }
        let id = &query["fld_id"];
        let parent = match tree.iter().find(|(_, known)| known == id) {
            _ if id == "0" => "",
            Some((path, _)) => path.as_str(),
            None => return json!({"status": 403, "msg": "Folder not exist or not yours"}),
        };
        let mut files = Vec::new();
        let mut folders = Vec::new();
        for (path, id) in tree {
            let (dir, name) = path.rsplit_once('/').unwrap();
            if dir != parent {
                continue;
            }
            if let Ok(fld_id) = id.parse::<u64>() {
                folders.push(json!({"name": name, "fld_id": fld_id}));
            } else if uri.path() == "/api/file/list" {
                files.push(
                    json!({"name": name, "file_code": id, "fld_id": query["fld_id"], "size": 1}),
                );
            } else {
                files.push(json!({"name": name, "file_code": id, "fld_id": query["fld_id"]}));
            }
        }
        let total = files.len();
        json!({"status": 200, "msg": "OK",
            "result": {"files": files, "folders": folders, "total_files": total}})
    }

    /// A connected provider whose cache knows the folders `/src` (fld 11)
    /// and `/dst` (fld 22), pointed at a v1 API double that answers
    /// `folder/move` with `move_body`. Returns it and the query strings of
    /// the `folder/move` calls.
    async fn provider_for_folder_move(
        move_body: &'static str,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let moves: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&moves);
        let app = axum::Router::new()
            .route(
                "/api/folder/move",
                axum::routing::get(move |uri: axum::http::Uri| {
                    seen.lock()
                        .unwrap()
                        .push(uri.query().unwrap_or("").to_string());
                    async move { move_body }
                }),
            )
            .route(
                "/api/folder/list",
                axum::routing::get(|uri: axum::http::Uri| async move {
                    axum::Json(tree_fixture_listing(
                        &[("/src".into(), "11".into()), ("/dst".into(), "22".into())],
                        &uri,
                    ))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        for (path, fld_id) in [("/src", 11), ("/dst", 22)] {
            provider.path_cache.insert(
                path.to_string(),
                CacheEntry {
                    is_dir: true,
                    fld_id,
                    fld_token: None,
                    file_code: String::new(),
                    size: 0,
                    modified: None,
                    hash: None,
                    read_at: Instant::now(),
                },
            );
        }
        (provider, moves)
    }

    #[tokio::test]
    async fn folder_move_sends_both_folder_ids() {
        let (mut provider, moves) = provider_for_folder_move(r#"{"status":200,"msg":"OK"}"#).await;
        provider.rename("/src", "/dst/src").await.expect("move");
        let moves = moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 1);
        assert!(moves[0].contains("fld_id=11"), "{moves:?}");
        assert!(moves[0].contains("dest_fld_id=22"), "{moves:?}");
    }

    #[tokio::test]
    async fn rename_refuses_an_existing_destination_before_moving() {
        let (mut provider, moves) =
            provider_with_cached_tree(&[("/src", "11"), ("/dst", "22"), ("/dst/src", "33")]).await;
        let outcome = provider.rename("/src", "/dst/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(moves.lock().unwrap().is_empty());
    }

    /// A connected provider whose cache knows `tree` (`path`, and the fld_id
    /// of a folder or the file code of a file), pointed at a double that
    /// lists the same tree and answers every other call Ok. Returns
    /// it and the `path?query` of every call that is not a listing.
    async fn provider_with_cached_tree(
        tree: &[(&str, &str)],
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_with_cached_tree_refusing(tree, "").await
    }

    /// [`provider_with_cached_tree`] whose API refuses every call to the
    /// endpoint path `refused` (in the body of an HTTP 200, as FileLu does).
    async fn provider_with_cached_tree_refusing(
        tree: &[(&str, &str)],
        refused: &'static str,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_with_cached_tree_double(tree, refused, false).await
    }

    /// [`provider_with_cached_tree_refusing`], and with `listings_fail` every
    /// listing answers a server error, so no lookup outside the cache can
    /// tell whether a name exists.
    async fn provider_with_cached_tree_double(
        tree: &[(&str, &str)],
        refused: &'static str,
        listings_fail: bool,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let live_tree = Arc::new(Mutex::new(
            tree.iter()
                .map(|(path, id)| (path.to_string(), id.to_string()))
                .collect::<Vec<_>>(),
        ));
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let listing = uri.path().ends_with("/list") || uri.path() == "/api/file/info";
            if !listing {
                let query = uri.query().unwrap_or("").replace("key=k&", "");
                seen.lock().unwrap().push(format!("{}?{query}", uri.path()));
            }
            let refuse = !refused.is_empty() && uri.path() == refused;
            let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
            let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
            let mut live_tree = live_tree.lock().unwrap();
            if !refuse && uri.path() == "/api/file/rename" {
                if let (Some(code), Some(name)) = (query.get("file_code"), query.get("name")) {
                    if let Some((path, _)) = live_tree.iter_mut().find(|(_, id)| id == code) {
                        let dir = path.rsplit_once('/').unwrap().0;
                        *path = format!("{dir}/{name}");
                    }
                }
            }
            let response = if listing && listings_fail || refuse {
                serde_json::json!({"status":403,"msg":"denied"})
            } else if listing {
                tree_fixture_listing(&live_tree, &uri)
            } else {
                serde_json::json!({"status":200,"msg":"OK"})
            };
            async move { axum::Json(response) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(format!("http://{addr}"));
        for (path, id) in tree {
            let is_dir = id.parse::<u64>().is_ok();
            provider.path_cache.insert(
                path.to_string(),
                CacheEntry {
                    is_dir,
                    fld_id: id.parse().unwrap_or(0),
                    fld_token: None,
                    file_code: if is_dir {
                        String::new()
                    } else {
                        id.to_string()
                    },
                    size: 0,
                    modified: None,
                    hash: None,
                    read_at: Instant::now(),
                },
            );
        }
        (provider, calls)
    }

    /// FileLu makes a second folder on every create, so mkdir looks the name
    /// up first. A lookup that fails is not "no such folder": creating anyway
    /// made the duplicate the lookup exists to prevent.
    #[tokio::test]
    async fn mkdir_creates_nothing_when_the_lookup_fails() {
        let (mut provider, calls) =
            provider_with_cached_tree_double(&[("/a", "5")], "", true).await;
        let outcome = provider.mkdir("/a/new").await;
        assert!(
            !matches!(outcome, Ok(()) | Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| !c.contains("folder/create")),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// The same-name lookup decides what the upload replaces. A lookup that
    /// fails cannot rule a file out: uploading anyway could leave two files
    /// with one name.
    #[tokio::test]
    async fn upload_sends_nothing_when_the_same_name_lookup_fails() {
        let (mut provider, calls) =
            provider_with_cached_tree_double(&[("/a", "5")], "", true).await;
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), b"x").unwrap();
        let outcome = provider
            .upload(&local.path().to_string_lossy(), "/a/f.txt", None)
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| !c.contains("upload/server")),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// The move keeps the old name, and the rename that followed named the
    /// file by that path in the destination: with a second `a.txt` there it
    /// could rename the wrong one. The rename now names it by its file code.
    #[tokio::test]
    async fn a_move_under_a_new_name_renames_the_file_by_its_code() {
        let (mut provider, calls) =
            provider_with_cached_tree(&[("/src", "11"), ("/dst", "22"), ("/src/a.txt", "AAA")])
                .await;
        provider
            .rename("/src/a.txt", "/dst/b.txt")
            .await
            .expect("move");
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "/api/file/set_folder?file_code=AAA&fld_id=22",
                "/api/file/rename?file_code=AAA&name=b.txt",
            ]
        );
    }

    /// FileLu keeps two items with one name side by side, so a move onto a
    /// folder that already holds the old name renames first, in the source
    /// folder, and never leaves two `a.txt` in `/dst`, even for a moment.
    #[tokio::test]
    async fn a_move_whose_destination_holds_the_old_name_renames_first() {
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/src", "11"),
            ("/dst", "22"),
            ("/src/a.txt", "AAA"),
            ("/dst/a.txt", "OTHER"),
        ])
        .await;
        provider
            .rename("/src/a.txt", "/dst/b.txt")
            .await
            .expect("move");
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "/api/file/rename?file_code=AAA&name=b.txt",
                "/api/file/set_folder?file_code=AAA&fld_id=22",
            ]
        );
    }

    #[tokio::test]
    async fn a_folder_move_whose_destination_holds_the_old_name_renames_first() {
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/src", "11"),
            ("/dst", "22"),
            ("/src/sub", "33"),
            ("/dst/sub", "44"),
        ])
        .await;
        provider.rename("/src/sub", "/dst/new").await.expect("move");
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "/api/folder/rename?fld_id=33&name=new",
                "/api/folder/move?fld_id=33&dest_fld_id=22",
            ]
        );
    }

    /// When the old name is taken at the destination and the new one at the
    /// source, either order would put two items under one name.
    #[tokio::test]
    async fn a_move_that_cannot_avoid_a_shared_name_changes_nothing() {
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/src", "11"),
            ("/dst", "22"),
            ("/src/a.txt", "AAA"),
            ("/src/b.txt", "BBB"),
            ("/dst/a.txt", "OTHER"),
        ])
        .await;
        let outcome = provider.rename("/src/a.txt", "/dst/b.txt").await;
        assert!(outcome.is_err(), "{outcome:?}");
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A second step that fails leaves the item half way: the error says what
    /// was done and where to look for it, in either order.
    #[tokio::test]
    async fn a_move_stopped_after_its_first_step_says_where_the_file_can_be() {
        let plain: &[(&str, &str)] = &[("/src", "11"), ("/dst", "22"), ("/src/a.txt", "AAA")];
        let taken: &[(&str, &str)] = &[
            ("/src", "11"),
            ("/dst", "22"),
            ("/src/a.txt", "AAA"),
            ("/dst/a.txt", "OTHER"),
        ];
        for (tree, refused, said) in [
            (
                plain,
                "/api/file/rename",
                "moved /src/a.txt to /dst/a.txt, but its rename to b.txt was not confirmed",
            ),
            (
                taken,
                "/api/file/set_folder",
                "renamed /src/a.txt to /src/b.txt, but its move to /dst was not confirmed",
            ),
        ] {
            let (mut provider, calls) = provider_with_cached_tree_refusing(tree, refused).await;
            let error = provider
                .rename("/src/a.txt", "/dst/b.txt")
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(said), "{refused}: {error}");
            assert_eq!(calls.lock().unwrap().len(), 2, "{refused}");
        }
    }

    /// Two items at one path: the path does not say which one is meant, so no
    /// change is sent. A folder beside a file of its name counts too.
    #[tokio::test]
    async fn nothing_is_changed_at_a_path_two_items_share() {
        for twin in ["BBB", "44"] {
            let (mut provider, calls) = provider_with_cached_tree(&[
                ("/d", "11"),
                ("/d/a.txt", "AAA"),
                ("/d/a.txt", twin),
                ("/d/new.txt", "NEW"),
            ])
            .await;
            let local = tempfile::NamedTempFile::new().unwrap();
            let source = local.path().to_string_lossy().into_owned();
            let outcomes = [
                provider.delete("/d/a.txt").await,
                provider.rmdir("/d/a.txt").await,
                provider.rename("/d/a.txt", "/d/b.txt").await,
                provider.set_file_privacy("/d/a.txt", true).await,
                provider.upload(&source, "/d/a.txt", None).await,
                provider.replace("/d/new.txt", "/d/a.txt").await,
            ];
            for outcome in outcomes {
                assert!(
                    matches!(outcome, Err(ProviderError::InvalidPath(_))),
                    "{twin}: {outcome:?}"
                );
            }
            assert_eq!(*calls.lock().unwrap(), Vec::<String>::new(), "{twin}");
        }
        // The mark belongs to that lookup: another path is changed as before.
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/d", "11"),
            ("/d/a.txt", "AAA"),
            ("/d/a.txt", "BBB"),
            ("/d/c.txt", "CCC"),
        ])
        .await;
        provider.delete("/d/a.txt").await.unwrap_err();
        provider.delete("/d/c.txt").await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);

        // Of two folders with one name, files go into the one that is shown.
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/d", "11"),
            ("/d", "22"),
            ("/d/shown.txt", "SHOWN"),
            ("/a.txt", "AAA"),
        ])
        .await;
        provider.path_cache.clear();
        let shown = provider.resolve_fld_id("/d").await.unwrap();
        provider.rename("/a.txt", "/d/a.txt").await.unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            [format!("/api/file/set_folder?file_code=AAA&fld_id={shown}")]
        );
    }

    /// FileLu can list two folders with one name in another order the next
    /// time: a file still goes into the one whose content was shown.
    #[tokio::test]
    async fn files_go_into_the_folder_shown_whatever_the_order_of_the_answer() {
        for first in [11, 22] {
            let root_reads = std::sync::atomic::AtomicUsize::new(0);
            let (mut provider, calls) = provider_against(move |_, path, query| {
                let result = match (path, query.get("fld_id").map_or("", String::as_str)) {
                    (LISTING, "0") => {
                        // The other order from the second answer on.
                        let again =
                            root_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0;
                        let id = if again { 33 - first } else { first };
                        serde_json::json!({"files": [{"name": "a.txt", "file_code": "AAA"}],
                            "folders": [{"name": "d", "fld_id": id},
                                        {"name": "d", "fld_id": 33 - id}]})
                    }
                    (LISTING, id) => serde_json::json!({"folders": [],
                        "files": [{"name": id, "file_code": format!("IN{id}")}]}),
                    _ => return r#"{"status":200}"#.to_string(),
                };
                serde_json::json!({"status": 200, "result": result}).to_string()
            })
            .await;
            let fld_id = provider.resolve_fld_id("/d").await.unwrap();
            let shown = provider.list("/d").await.unwrap().remove(0).name;
            assert_eq!(shown, fld_id.to_string(), "{first}");
            provider.rename("/a.txt", "/d/a.txt").await.unwrap();
            assert_eq!(
                *calls.lock().unwrap(),
                [format!("/api/file/set_folder?file_code=AAA&fld_id={shown}")],
                "{first}"
            );
        }
    }

    /// The names a clone may take skip what the folder holds, folders too.
    #[tokio::test]
    async fn a_clone_takes_the_first_name_nothing_has() {
        let (mut provider, calls) = provider_against(move |_, path, _| {
            if path.ends_with("/file/clone") {
                return r#"{"status":200,"result":{"filecode":"NEW"}}"#.into();
            }
            if path != LISTING {
                return r#"{"status":200,"msg":"OK"}"#.into();
            }
            serde_json::json!({"status": 200, "result": {
                "files": [
                    {"name": "a.txt", "file_code": "SRC"},
                    {"name": "a_copy2.txt", "file_code": "TWO"}
                ],
                "folders": [{"name": "a_copy.txt", "fld_id": 7}]
            }})
            .to_string()
        })
        .await;
        let names = FileLuProvider::clone_names("a.txt");
        provider.clone_file("/a.txt", &names).await.unwrap();
        let seen = calls.lock().unwrap().clone();
        let renamed: Vec<_> = seen.iter().filter(|c| c.contains("/file/rename")).collect();
        assert_eq!(
            renamed,
            ["/api/file/rename?file_code=NEW&name=a_copy3.txt"],
            "{seen:?}"
        );
        // With none left nothing is cloned.
        calls.lock().unwrap().clear();
        let error = provider
            .clone_file("/a.txt", &names[..2])
            .await
            .unwrap_err();
        assert!(
            matches!(error, ProviderError::AlreadyExists(_)),
            "{error:?}"
        );
        assert_eq!(*calls.lock().unwrap(), Vec::<String>::new());
    }

    /// A file fetched from an address is refused when its folder holds a folder
    /// of that name; the name can be a token, so the error keeps it out.
    #[tokio::test]
    async fn a_remote_upload_does_not_take_the_name_of_a_folder() {
        let (mut provider, calls) =
            provider_with_cached_tree(&[("/d", "7"), ("/d/a b", "8")]).await;
        let error = provider
            .remote_url_upload("https://example.invalid/x/a%20b?k=1", "/d")
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::InvalidPath(_)), "{error:?}");
        assert!(!error.to_string().contains("a b"), "{error}");
        assert_eq!(*calls.lock().unwrap(), Vec::<String>::new());
    }

    /// `replace` is the verb for "put this over that" (CLI `edit`, MCP
    /// `remote_edit`, the AeroCrypt marker publish), and the trait default
    /// forwards it to `rename`, which refuses an occupied destination. The
    /// file there is renamed aside, the new one takes its name, and only then
    /// is the old one removed.
    #[tokio::test]
    async fn replace_sets_the_old_file_aside_renames_the_new_one_in_then_removes_it() {
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/dst", "22"),
            ("/dst/a.txt", "OLD"),
            ("/dst/a.txt.tmp", "NEW"),
        ])
        .await;
        provider
            .replace("/dst/a.txt.tmp", "/dst/a.txt")
            .await
            .expect("replace");
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(
            calls[0].starts_with("/api/file/rename?file_code=OLD&name=.aeroftp-replaced-")
                && calls[0].ends_with(".a.txt"),
            "{calls:?}"
        );
        assert_eq!(calls[1], "/api/file/rename?file_code=NEW&name=a.txt");
        assert_eq!(calls[2], "/api/file/remove?file_code=OLD&remove=1");
        assert!(provider.replace_sets_aside(), "what the edit opt-in asks");
    }

    /// Once the new file has the name, the replace is done: a failed delete
    /// of the file set aside leaves a leftover to report, not a failure. An
    /// error there made callers undo or retry a replace that had happened.
    #[tokio::test]
    async fn a_replace_whose_final_delete_fails_is_done_and_says_what_is_left() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        let (mut provider, calls) = provider_with_cached_tree_refusing(
            &[
                ("/dst", "22"),
                ("/dst/a.txt", "OLD"),
                ("/dst/a.txt.tmp", "NEW"),
            ],
            "/api/file/remove",
        )
        .await;
        provider
            .replace("/dst/a.txt.tmp", "/dst/a.txt")
            .await
            .expect("the new file has the name: the replace is done");
        assert_eq!(
            calls.lock().unwrap()[1],
            "/api/file/rename?file_code=NEW&name=a.txt"
        );
        // The warning a front end shows the user names the leftover.
        let warnings = crate::providers::take_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("set aside as /dst/.aeroftp-replaced-")),
            "the leftover is named where it is: {warnings:?}"
        );
    }

    /// A file moved onto a folder the listing shows is refused before any
    /// call, like a move onto a file: FileLu keeps two items with one name.
    #[tokio::test]
    async fn a_file_onto_an_existing_folder_is_refused_before_any_call() {
        let (mut provider, calls) =
            provider_with_cached_tree(&[("/dst", "22"), ("/dst/c.txt", "CCC"), ("/dst/d", "33")])
                .await;
        let outcome = provider.rename("/dst/c.txt", "/dst/d").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A replace puts one file in place of another. Onto a folder it set the
    /// whole folder aside and deleted it, contents and all and with no trash,
    /// to leave a file under its name; a folder onto a file did the reverse.
    /// Both are refused before any call.
    #[tokio::test]
    async fn a_replace_across_file_and_folder_is_refused_before_any_call() {
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/src", "11"),
            ("/dst", "22"),
            ("/src/a.txt", "AAA"),
            ("/src/f.txt", "FFF"),
        ])
        .await;
        for (from, to) in [("/src/a.txt", "/dst"), ("/dst", "/src/f.txt")] {
            let outcome = provider.replace(from, to).await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{from} -> {to}: {outcome:?}"
            );
        }
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// FileLu answers HTTP 200 and puts the refusal in the body: reading
    /// only the transport status reported a move that never happened.
    #[tokio::test]
    async fn folder_move_refused_in_the_body_is_an_error() {
        let (mut provider, _) =
            provider_for_folder_move(r#"{"status":403,"msg":"Folder not accessible"}"#).await;
        let outcome = provider.rename("/src", "/dst/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m == "FileLu mutation returned API error 403"),
            "{outcome:?}"
        );
    }

    /// Upload a 300 KB file to the root through a local API double: an empty
    /// root listing (no file to replace), `upload/server` pointing at the
    /// double, and `upload_body` as the upload server's answer. Returns the
    /// outcome and the progress updates.
    async fn upload_against_fixture(
        upload_body: &'static str,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        let (outcome, updates, _) = upload_against_fixture_logged(upload_body, false).await;
        (outcome, updates)
    }

    /// [`upload_against_fixture`], optionally with an upload server that
    /// answers its first request 503, and the log of the requests it read.
    async fn upload_against_fixture_logged(
        upload_body: &'static str,
        busy_first: bool,
    ) -> (
        Result<(), ProviderError>,
        Vec<(u64, u64)>,
        crate::providers::upload_progress::fixture::Received,
    ) {
        upload_against_fixture_mode(upload_body, busy_first, false).await
    }

    async fn upload_against_fixture_mode(
        upload_body: &'static str,
        busy_first: bool,
        batch: bool,
    ) -> (
        Result<(), ProviderError>,
        Vec<(u64, u64)>,
        crate::providers::upload_progress::fixture::Received,
    ) {
        use crate::providers::upload_progress::fixture::{
            recorder, serve_logged, temp_file, Route,
        };
        let upload = Route::post("/up", 200, upload_body);
        let upload = if busy_first {
            upload.busy_first()
        } else {
            upload
        };
        let (origin, server, received) = serve_logged(vec![
            Route::get(
                "/api/folder/list",
                200,
                r#"{"status":200,"result":{"files":[],"folders":[],"total_files":0}}"#,
            ),
            Route::get(
                "/api/upload/server",
                200,
                r#"{"status":200,"sess_id":"s1","result":"{base}/up"}"#,
            ),
            upload,
        ])
        .await;
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(origin);
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = if batch {
            use crate::provider_transfer_executor::{
                ProviderExecutorSessionModel, ProviderUploadExecutor,
            };
            use crate::transfer_orchestrator::TransferExecutor;
            let executor = ProviderUploadExecutor::new(
                std::sync::Arc::new(crate::transfer_event_sink::NoopTransferSink),
                std::sync::Arc::new(tokio::sync::Mutex::new(Some(Box::new(provider)))),
                crate::transfer_settings::ResolvedTransferSettings {
                    requested_max_concurrent: 1,
                    max_concurrent: 1,
                    retry_count: 2,
                    timeout_seconds: 30,
                    download_segments: crate::transfer_settings::ResolvedDownloadSegments::explicit(
                        1,
                    ),
                    sftp_download_preset: None,
                },
                None,
                tokio_util::sync::CancellationToken::new(),
                ProviderExecutorSessionModel::LockedSingle {
                    provider_type: Some(ProviderType::FileLu),
                },
                crate::transfer_dag::TransferCapabilities::default(),
            );
            let result = executor
                .execute(crate::transfer_domain::TransferEntry {
                    id: "uncertain-filelu".into(),
                    display_name: "f.bin".into(),
                    remote_path: "/f.bin".into(),
                    local_path: file.path().to_string_lossy().into_owned(),
                    size: 300 * 1024,
                    modified: None,
                })
                .await;
            assert_eq!(executor.take_transfer_attempts("uncertain-filelu"), Some(1));
            assert!(
                matches!(result, crate::transfer_domain::TransferOutcome::Failed(_)),
                "{result:?}"
            );
            Err(ProviderError::TransferFailed(
                "uncertain batch fixture".into(),
            ))
        } else {
            provider
                .upload(file.path().to_str().unwrap(), "/f.bin", Some(callback))
                .await
        };
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates, received)
    }

    /// A gateway can return 503 after consuming and committing the upload.
    /// Do not create another file, and do not announce completion without ACK.
    #[tokio::test]
    async fn an_ambiguous_upload_is_sent_once_with_its_whole_body() {
        let (outcome, updates, received) =
            upload_against_fixture_logged(r#"[{"file_code":"abc","file_status":"OK"}]"#, true)
                .await;
        assert!(outcome.is_err(), "{outcome:?}");
        let uploads: Vec<usize> = received
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| *path == "/up")
            .map(|&(_, len)| len)
            .collect();
        assert_eq!(uploads.len(), 1, "{uploads:?}");
        assert!(
            uploads[0] > 300 * 1024,
            "the first attempt must retain the multipart body: {uploads:?}"
        );
        let total = 300 * 1024;
        crate::providers::upload_progress::fixture::assert_real_progress(&updates, total, false);
        assert!(
            !updates.iter().any(|&(sent, _)| sent == total),
            "no acknowledgement, no 100 percent"
        );
    }

    #[tokio::test]
    async fn the_batch_does_not_recreate_an_ambiguous_filelu_upload() {
        let (outcome, _, received) =
            upload_against_fixture_mode(r#"[{"file_code":"abc","file_status":"OK"}]"#, true, true)
                .await;
        assert!(outcome.is_err());
        let uploads: Vec<_> = received
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| *path == "/up")
            .map(|(_, len)| *len)
            .collect();
        assert_eq!(
            uploads.len(),
            1,
            "the executor must respect the transport's replay policy"
        );
        assert!(uploads[0] > 300 * 1024);
    }

    /// The multipart upload streams the file: the bar follows the bytes going
    /// out and reaches 100 only once the upload server has returned a file
    /// code. An answer without one is a failed upload and never shows 100.
    #[tokio::test]
    async fn upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates) =
            upload_against_fixture(r#"[{"file_code":"abc","file_status":"OK"}]"#).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) = upload_against_fixture(r#"[{"file_status":"OK"}]"#).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    #[test]
    fn test_normalize_path() {
        assert_eq!(FileLuProvider::normalize_path("/"), "/");
        assert_eq!(FileLuProvider::normalize_path("/foo/"), "/foo");
        assert_eq!(FileLuProvider::normalize_path("foo/bar"), "/foo/bar");
        assert_eq!(FileLuProvider::normalize_path(""), "/");
    }

    #[test]
    fn test_is_filelu_transient_5xx_matches_http_codes() {
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("HTTP 500: internal server error".into())
        ));
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("HTTP 502: bad gateway".into())
        ));
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("HTTP 503".into())
        ));
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("HTTP 504".into())
        ));
    }

    #[test]
    fn test_is_filelu_transient_5xx_matches_body_status() {
        for status in [500, 502, 503, 504] {
            assert!(FileLuProvider::is_filelu_transient_5xx(
                &ProviderError::ServerError(format!("FileLu mutation returned API error {status}"))
            ));
        }
        for status in [400, 403, 5000, 5030] {
            assert!(!FileLuProvider::is_filelu_transient_5xx(
                &ProviderError::ServerError(format!("FileLu mutation returned API error {status}"))
            ));
        }
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("API error 500".into())
        ));
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("API error 503".into())
        ));
    }

    #[test]
    fn test_is_filelu_transient_5xx_rejects_numbers_that_only_start_with_500() {
        for message in ["Upload contains 5000 chunks", "Remaining quota: 500 MB"] {
            assert!(
                !FileLuProvider::is_filelu_transient_5xx(&ProviderError::ServerError(
                    message.into()
                )),
                "one quoted quantity is not one HTTP 500 response: {message}"
            );
        }
    }

    #[test]
    fn test_is_filelu_transient_5xx_rejects_4xx_and_other() {
        assert!(!FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("HTTP 400: bad request".into())
        ));
        assert!(!FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("HTTP 404: not found".into())
        ));
        assert!(!FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("API error 403".into())
        ));
        assert!(!FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::NotFound("missing".into())
        ));
        assert!(!FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::AlreadyExists("dup".into())
        ));
    }

    #[test]
    fn test_is_filelu_transient_5xx_matches_text_aliases() {
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("Internal Server Error".into())
        ));
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::NetworkError("Bad Gateway upstream".into())
        ));
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("service unavailable".into())
        ));
        assert!(FileLuProvider::is_filelu_transient_5xx(
            &ProviderError::ServerError("Gateway Timeout".into())
        ));
    }

    #[test]
    fn test_deserialize_size_from_number() {
        let json = r#"{"size":1024}"#;
        let e: FileEntry = serde_json::from_str(json).unwrap();
        assert_eq!(e.size, Some(1024));
    }

    #[test]
    fn test_deserialize_size_from_string() {
        let json = r#"{"size":"2048"}"#;
        let e: FileEntry = serde_json::from_str(json).unwrap();
        assert_eq!(e.size, Some(2048));
    }

    #[test]
    fn test_deserialize_size_null() {
        let json = r#"{"size":null}"#;
        let e: FileEntry = serde_json::from_str(json).unwrap();
        assert_eq!(e.size, None, "a size that is not stated is never 0");
    }

    #[test]
    fn test_deserialize_filelu_fields() {
        let json = r#"{
            "file_code": "218qmsppykci",
            "name": "kodi.exe",
            "size": 77567958,
            "uploaded": "2026-03-12 11:58:00",
            "hash": "73b6231c2379602a2266fbb0b94e9f302629426",
            "direct_link": "https://d1028.cdnguest.space/example/kodi.exe",
            "link": "https://filelu.com/218qmsppykci",
            "public": 0
        }"#;
        let entry: FileEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.name.as_deref(), Some("kodi.exe"));
        assert_eq!(
            entry.hash.as_deref(),
            Some("73b6231c2379602a2266fbb0b94e9f302629426")
        );
        assert_eq!(
            entry.link.as_deref(),
            Some("https://filelu.com/218qmsppykci")
        );
        assert_eq!(entry.is_public, Some(false));
    }

    /// `(FileLu wall-clock time, the UTC instant it names)`.
    const EASTERN_TO_UTC: &[(&str, &str)] = &[
        // Measured: uploaded at about 20:29:02Z and 08:59:09Z in April 2026
        // (EDT), and at 10:31Z on 2026-11-01 after the switch (EST).
        ("2026-04-17 16:29:19", "2026-04-17T20:29:19Z"),
        ("2026-04-18 05:00:28", "2026-04-18T09:00:28Z"),
        ("2026-11-01 05:31:00", "2026-11-01T10:31:00Z"),
        // 2026 starts daylight time on Sunday 8 March: the last standard
        // second, the skipped hour (read as standard), the first daylight one.
        ("2026-03-08 01:59:59", "2026-03-08T06:59:59Z"),
        ("2026-03-08 02:30:00", "2026-03-08T07:30:00Z"),
        ("2026-03-08 03:00:00", "2026-03-08T07:00:00Z"),
        // 2026 ends it on Sunday 1 November: the last unambiguous daylight
        // second, the repeated hour (read as daylight), standard time again.
        ("2026-11-01 00:59:59", "2026-11-01T04:59:59Z"),
        ("2026-11-01 01:30:00", "2026-11-01T05:30:00Z"),
        ("2026-11-01 02:00:00", "2026-11-01T07:00:00Z"),
        // 2027: Sunday 14 March and Sunday 7 November, so the rule is the
        // weekday, not a fixed date.
        ("2027-03-13 12:00:00", "2027-03-13T17:00:00Z"),
        ("2027-03-14 03:00:00", "2027-03-14T07:00:00Z"),
        ("2027-11-06 12:00:00", "2027-11-06T16:00:00Z"),
        ("2027-11-07 02:00:00", "2027-11-07T07:00:00Z"),
        // Deep winter and deep summer.
        ("2026-01-15 12:00:00", "2026-01-15T17:00:00Z"),
        ("2026-07-15 12:00:00", "2026-07-15T16:00:00Z"),
    ];

    /// Every sample and boundary of [`EASTERN_TO_UTC`] converts to its instant,
    /// and the single parser reads it back as the same one.
    #[test]
    fn filelu_eastern_times_become_utc_instants() {
        for (eastern, utc) in EASTERN_TO_UTC {
            assert_eq!(filelu_time_to_utc(eastern), *utc, "{eastern}");
            // The single parser reads the result as the same instant.
            assert_eq!(
                crate::parse_remote_mtime(&filelu_time_to_utc(eastern)),
                crate::parse_remote_mtime(utc),
                "{eastern}"
            );
        }
    }

    /// `pre_utc_fix_reading` inverts the conversion for every instant it
    /// produces, and has no answer for the one it never produces.
    #[test]
    fn the_pre_fix_reading_is_the_eastern_string_taken_as_utc() {
        for (eastern, _) in EASTERN_TO_UTC {
            if *eastern == "2026-03-08 02:30:00" {
                // The skipped March hour, which FileLu never writes: its
                // instant reads back as the real daylight time 03:30.
                continue;
            }
            let instant = crate::parse_remote_datetime(&filelu_time_to_utc(eastern)).unwrap();
            let old = crate::parse_remote_datetime(eastern).unwrap();
            assert_eq!(pre_utc_fix_reading(instant), Some(old), "{eastern}");
        }
        let skipped = crate::parse_remote_datetime("2026-03-08T07:30:00Z").unwrap();
        assert_eq!(
            pre_utc_fix_reading(skipped),
            crate::parse_remote_datetime("2026-03-08 03:30:00")
        );
        // The standard-time 01:30 of 1 November is never produced.
        let repeated = crate::parse_remote_datetime("2026-11-01T06:30:00Z").unwrap();
        assert_eq!(pre_utc_fix_reading(repeated), None);
    }

    /// FileLu keeps no comparable modification-time precision.
    #[test]
    fn filelu_times_stay_out_of_sync_comparisons() {
        // Baselines and indexes written before the UTC fix hold FileLu times
        // 4 or 5 hours early; a comparable precision would make every such
        // file look changed on the server at the first sync after the update.
        assert_eq!(
            crate::providers::declared_mtime_precision(ProviderType::FileLu),
            None
        );
    }

    /// A local copy stamped with the old reading is downloaded once more, and
    /// skipped once it carries the real time.
    #[test]
    fn a_file_downloaded_before_the_utc_fix_is_fetched_once_more_then_skipped() {
        // A download before the fix stamped the local copy with the old
        // reading, 4 hours early here. A folder download with
        // "overwrite if newer" or "skip if identical" then sees FileLu's file
        // as newer and fetches it once; the new copy carries the real time and
        // every later run skips it.
        let old = crate::parse_remote_datetime("2026-04-17 16:29:19").unwrap();
        let now = crate::parse_remote_datetime("2026-04-17T20:29:19Z").unwrap();
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"1234567").unwrap();
        for action in ["overwrite_if_newer", "skip_if_identical"] {
            crate::preserve_remote_mtime_dt(&path, Some(old));
            let meta = std::fs::metadata(&path).unwrap();
            assert!(
                !crate::should_skip_file_download(action, Some(now), 7, &meta),
                "{action}"
            );
            crate::preserve_remote_mtime_dt(&path, Some(now));
            let meta = std::fs::metadata(&path).unwrap();
            assert!(
                crate::should_skip_file_download(action, Some(now), 7, &meta),
                "{action}"
            );
        }
    }

    /// Times in any other shape pass through unchanged.
    #[test]
    fn only_the_exact_filelu_shape_is_shifted() {
        for raw in [
            "2026-11-01T10:31:00Z",
            "2026-11-01T05:31:00",
            "2026-11-01 05:31:00+00:00",
            "2026-11-01 05:31",
            "2026-11-01",
            "2026-13-01 05:31:00",
            "yesterday",
            "",
        ] {
            assert_eq!(filelu_time_to_utc(raw), raw, "{raw}");
        }
        // Surrounding blanks are not part of the shape.
        assert_eq!(
            filelu_time_to_utc(" 2026-11-01 05:31:00 "),
            "2026-11-01T10:31:00Z"
        );
    }

    /// Listing and version entries carry `uploaded` as a UTC instant, and an
    /// absent or null time stays None.
    #[test]
    fn listing_and_version_times_deserialize_as_utc() {
        let file: FileEntry =
            serde_json::from_str(r#"{"name":"a","size":1,"uploaded":"2026-04-17 16:29:19"}"#)
                .unwrap();
        assert_eq!(file.uploaded.as_deref(), Some("2026-04-17T20:29:19Z"));
        let file: FileEntry = serde_json::from_str(r#"{"name":"a","size":1}"#).unwrap();
        assert_eq!(file.uploaded, None);
        let file: FileEntry =
            serde_json::from_str(r#"{"name":"a","size":1,"uploaded":null}"#).unwrap();
        assert_eq!(file.uploaded, None);
        let version: VersionEntry =
            serde_json::from_str(r#"{"code":"V1","size":1,"uploaded":"2026-11-01 05:31:00"}"#)
                .unwrap();
        assert_eq!(version.uploaded.as_deref(), Some("2026-11-01T10:31:00Z"));
    }

    /// Requested 265: a start folder that is missing, or is a file, connected
    /// at the root without a word, and the next write went there.
    #[tokio::test]
    async fn a_start_folder_that_does_not_open_refuses_the_connect() {
        let (mut provider, _) = provider_against(|_, path, query| {
            let root = query.get("folder_path").map(String::as_str) == Some("/");
            let page_one = query.get("page").is_none_or(|p| p == "1");
            match path {
                "/api/account/info" => {
                    r#"{"status":200,"result":{"email":"a@example.test"}}"#.to_string()
                }
                LISTING if root && page_one => r#"{"status":200,"result":{"files":[{"name":"notes.txt","file_code":"N","size":3}],"folders":[{"name":"target","fld_id":7}]}}"#
                    .to_string(),
                LISTING => {
                    r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string()
                }
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        provider.config.initial_path = Some("/target".into());
        let opened = provider.connect().await;
        assert!(opened.is_ok(), "setup, a folder that is there: {opened:?}");
        assert_eq!(provider.current_fld_id, 7, "setup");
        for folder in ["/missing", "/notes.txt"] {
            provider.config.initial_path = Some(folder.into());
            let outcome = provider.connect().await;
            super::super::assert_start_folder_refused(&outcome, &provider, folder);
            assert!(provider.account_email().is_none(), "{folder}");
        }
    }

    /// `list` and `stat` report the converted instant for a file FileLu lists
    /// on the Eastern clock.
    #[tokio::test]
    async fn list_and_stat_report_the_utc_instant() {
        let (mut provider, _) = provider_against(|_, path, query| {
            let root = query.get("folder_path").map(String::as_str) == Some("/");
            let page_one = query.get("page").is_none_or(|p| p == "1");
            match path {
                LISTING if !page_one => {
                    r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string()
                }
                LISTING if root => {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                }
                LISTING => r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"CUR","size":9,"uploaded":"2026-04-17 16:29:19"}],"folders":[]}}"#
                    .to_string(),
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        let listed = provider.list("/d").await.unwrap();
        let file = listed.iter().find(|e| e.name == "f.txt").unwrap();
        assert_eq!(file.modified.as_deref(), Some("2026-04-17T20:29:19Z"));
        let stat = provider.stat("/d/f.txt").await.unwrap();
        assert_eq!(stat.modified.as_deref(), Some("2026-04-17T20:29:19Z"));
    }

    /// `deleted_ago_hours` reads in seconds from a string, a number or a
    /// fraction, invalid values read as None, and the field never reaches the
    /// frontend.
    #[test]
    fn trash_age_in_hours_is_read_as_seconds() {
        let read = |json: &str| -> DeletedFileEntry { serde_json::from_str(json).unwrap() };
        assert_eq!(
            read(r#"{"file_code":"A","deleted_ago_hours":"2"}"#).deleted_ago_hours_as_secs,
            Some(7200)
        );
        assert_eq!(
            read(r#"{"file_code":"A","deleted_ago_hours":1.5}"#).deleted_ago_hours_as_secs,
            Some(5400)
        );
        assert_eq!(
            read(r#"{"file_code":"A","deleted_ago_hours":"0.25"}"#).deleted_ago_hours_as_secs,
            Some(900)
        );
        for bad in [r#""-1""#, r#""soon""#, r#""""#, "null", "-3"] {
            let entry = read(&format!(r#"{{"file_code":"A","deleted_ago_hours":{bad}}}"#));
            assert_eq!(entry.deleted_ago_hours_as_secs, None, "{bad}");
        }
        assert_eq!(
            read(r#"{"file_code":"A","deleted_ago_sec":"90"}"#).deleted_ago_sec,
            Some(90)
        );
        let entry = read(r#"{"file_code":"A","deleted":"2026-11-01 05:31:00"}"#);
        assert_eq!(entry.deleted.as_deref(), Some("2026-11-01T10:31:00Z"));
        // The hours field never reaches the frontend under any name.
        let sent =
            serde_json::to_value(read(r#"{"file_code":"A","deleted_ago_hours":"2"}"#)).unwrap();
        assert!(sent.get("deleted_ago_hours").is_none(), "{sent}");
        assert!(sent.get("deleted_ago_hours_as_secs").is_none(), "{sent}");
    }

    /// The trash listing fills `deleted_ago_sec` from the hours when the
    /// seconds are missing, and keeps the seconds when FileLu sent them.
    #[tokio::test]
    async fn the_trash_listing_fills_seconds_from_hours() {
        let (mut provider, _) = provider_against(|_, path, _| match path {
            "/api/files/deleted" => serde_json::json!({
                "status": 200,
                "result": [
                    {"file_code": "H", "name": "h.txt", "deleted_ago_hours": "3"},
                    {"file_code": "S", "name": "s.txt", "deleted_ago_sec": 40, "deleted_ago_hours": "3"},
                    {"file_code": "N", "name": "n.txt"}
                ]
            })
            .to_string(),
            _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
        })
        .await;
        let trash = provider.list_deleted_files().await.unwrap();
        let ages: Vec<(Option<&str>, Option<u64>)> = trash
            .iter()
            .map(|e| (e.file_code.as_deref(), e.deleted_ago_sec))
            .collect();
        assert_eq!(
            ages,
            [
                (Some("H"), Some(10_800)),
                (Some("S"), Some(40)),
                (Some("N"), None)
            ]
        );
    }

    /// A provider whose trash holds `A`, `B` and `C` (and rows with no file
    /// code and a blank one), where `file/permanent_delete` refuses `refused` and every other
    /// call succeeds. Returns it and the calls that are not listings.
    async fn provider_with_three_trashed(
        refused: Option<&'static str>,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_against(move |_, path, query| match path {
            "/api/files/deleted" => serde_json::json!({
                "status": 200,
                "result": [
                    {"file_code": "A", "name": "a.txt", "deleted_ago_hours": "1"},
                    {"name": "no-code.txt"},
                    {"file_code": " ", "name": "blank-code.txt"},
                    {"file_code": "B", "name": "b.txt", "deleted_ago_hours": "1"},
                    {"file_code": "C", "name": "c.txt", "deleted_ago_hours": "1"}
                ]
            })
            .to_string(),
            "/api/file/permanent_delete"
                if refused.is_some() && query.get("file_code").map(String::as_str) == refused =>
            {
                r#"{"status":403,"msg":"denied"}"#.to_string()
            }
            _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
        })
        .await
    }

    /// Emptying deletes every trashed file by its code and counts the rows it
    /// left because they have no usable code.
    #[tokio::test]
    async fn emptying_the_trash_deletes_each_file_by_its_code() {
        let (mut provider, calls) = provider_with_three_trashed(None).await;
        assert_eq!(
            provider.empty_trash().await.unwrap(),
            TrashEmptied {
                deleted: 3,
                left_without_code: 2
            }
        );
        let calls = calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            [
                "/api/files/deleted?",
                "/api/file/permanent_delete?file_code=A",
                "/api/file/permanent_delete?file_code=B",
                "/api/file/permanent_delete?file_code=C",
            ]
        );
    }

    /// A refused delete stops the emptying, reports how many files went before
    /// it, and nothing after it is tried.
    #[tokio::test]
    async fn emptying_the_trash_stops_at_the_first_refusal_and_says_how_far_it_got() {
        let (mut provider, calls) = provider_with_three_trashed(Some("B")).await;
        let (emptied, error) = provider.empty_trash().await.unwrap_err();
        assert_eq!(emptied, 1, "{error}");
        let calls = calls.lock().unwrap().clone();
        assert!(
            calls.contains(&"/api/file/permanent_delete?file_code=B".to_string()),
            "the refused item was tried: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.ends_with("file_code=C")),
            "nothing after the refusal: {calls:?}"
        );
    }

    /// Restore and permanent delete call FileLu with the file code they were
    /// given, and a refusal is an error.
    #[tokio::test]
    async fn restore_and_delete_from_the_trash_name_the_file_code() {
        let (mut provider, calls) = provider_with_three_trashed(None).await;
        provider.restore_deleted_file("A").await.unwrap();
        provider.permanent_delete_file("B").await.unwrap();
        let calls = calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            [
                "/api/file/restore?file_code=A&restore=1",
                "/api/file/permanent_delete?file_code=B",
            ]
        );
        let (mut provider, _) = provider_with_three_trashed(Some("B")).await;
        assert!(provider.permanent_delete_file("B").await.is_err());
    }

    #[test]
    fn test_mime_from_ext() {
        assert_eq!(mime_from_ext("pdf"), "application/pdf");
        assert_eq!(mime_from_ext("MP3"), "audio/mpeg");
        assert_eq!(mime_from_ext("unknown_ext"), "application/octet-stream");
    }

    /// What a double of [`provider_against`] is asked for a folder: the rows
    /// of `folder_path`.
    const LISTING: &str = "the rows of a folder";

    /// [`raw_provider_against`] whose `respond` says only what each folder
    /// holds, for [`LISTING`]. Here those rows are what FileLu's two listings
    /// by folder id and `file/info` answer: the sizes only in the last two,
    /// the total and the folder id of each file added when left out.
    async fn provider_against(
        respond: impl Fn(&str, &str, &HashMap<String, String>) -> String + Send + Sync + 'static,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use serde_json::{json, Value};
        let paths = std::sync::Mutex::new(HashMap::from([("0".to_string(), "/".to_string())]));
        let sizes = std::sync::Mutex::new(HashMap::<String, Value>::new());
        raw_provider_against(move |origin, path, query| {
            if path == "/api/file/info" {
                let sizes = sizes.lock().unwrap();
                let rows: Vec<_> = query["file_code"]
                    .split(',')
                    .map(|code| json!({"filecode": code, "size": sizes.get(code)}))
                    .collect();
                return json!({"status": 200, "result": rows}).to_string();
            }
            if path != "/api/folder/list" && path != "/api/file/list" {
                return respond(origin, path, query);
            }
            let id = query["fld_id"].clone();
            let Some(folder) = paths.lock().unwrap().get(&id).cloned() else {
                return r#"{"status":403,"msg":"Folder not exist or not yours"}"#.to_string();
            };
            let mut query = query.clone();
            query.insert("folder_path".into(), folder.clone());
            let text = respond(origin, LISTING, &query);
            let Ok(mut answer) = serde_json::from_str::<Value>(&text) else {
                return text;
            };
            let Some(result) = answer.get_mut("result").and_then(Value::as_object_mut) else {
                return text;
            };
            for row in result
                .get("folders")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let (Some(name), Some(id)) = (row["name"].as_str(), row["fld_id"].as_u64()) {
                    let path = format!("{}/{name}", folder.trim_end_matches('/'));
                    paths.lock().unwrap().insert(id.to_string(), path);
                }
            }
            let mut count = 0;
            let files = result.get_mut("files").and_then(Value::as_array_mut);
            for row in files.into_iter().flatten() {
                count += 1;
                let Some(row) = row.as_object_mut() else {
                    continue;
                };
                row.entry("fld_id").or_insert(json!(id));
                let size = row.remove("size").unwrap_or(json!(1));
                if let Some(code) = row.get("file_code").and_then(Value::as_str) {
                    sizes.lock().unwrap().insert(code.to_string(), size.clone());
                }
                if path == "/api/file/list" {
                    row.insert("size".into(), size);
                }
            }
            result.entry("total_files").or_insert(json!(count));
            answer.to_string()
        })
        .await
    }

    /// A connected provider against a double where `respond(origin, path,
    /// query)` answers every call. Returns it and, in arrival order, every
    /// call that is not a lookup as `path?query` (the key left out), with a
    /// POST body after a space.
    async fn raw_provider_against(
        respond: impl Fn(&str, &str, &HashMap<String, String>) -> String + Send + Sync + 'static,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let base = origin.clone();
        let respond = Arc::new(respond);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri, body: axum::body::Bytes| {
                let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
                let query: HashMap<String, String> = url
                    .query_pairs()
                    .into_owned()
                    .filter(|(key, _)| key != "key")
                    .collect();
                if !uri.path().ends_with("/list") && uri.path() != "/api/file/info" {
                    let shown: Vec<String> = url
                        .query_pairs()
                        .filter(|(key, _)| key != "key")
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect();
                    let mut line = format!("{}?{}", uri.path(), shown.join("&"));
                    if !body.is_empty() {
                        line.push(' ');
                        line.push_str(&String::from_utf8_lossy(&body));
                    }
                    seen.lock().unwrap().push(line);
                }
                let text = respond(&base, uri.path(), &query);
                // "!404 body" answers with that status.
                let (status, text) = match text.strip_prefix('!').and_then(|t| t.split_once(' ')) {
                    Some((code, rest)) => (
                        axum::http::StatusCode::from_u16(code.parse().unwrap()).unwrap(),
                        rest.to_string(),
                    ),
                    None => (axum::http::StatusCode::OK, text),
                };
                async move {
                    (
                        status,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        text,
                    )
                }
            },
        ));
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(origin);
        (provider, calls)
    }

    /// An upload into `/d` (fld_id 7) against a double that lists `before`
    /// in `/d` until the file arrives and `after` from then on, each as
    /// `(name, file_code)`, and gives the upload the code `NEW`. Returns the
    /// outcome and the calls, as [`provider_against`] records them.
    async fn upload_into_d(
        name: &str,
        before: &'static [(&'static str, &'static str)],
        after: &'static [(&'static str, &'static str)],
    ) -> (Result<(), ProviderError>, Vec<String>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let arrived = std::sync::Arc::new(AtomicBool::new(false));
        let (mut provider, calls) = provider_against(move |origin, path, query| {
            let files = |entries: &[(&str, &str)]| {
                entries
                    .iter()
                    .map(|(n, c)| serde_json::json!({"name": n, "file_code": c, "size": 1}))
                    .collect::<Vec<_>>()
            };
            let page_one = query.get("page").is_none_or(|p| p == "1");
            match path {
                LISTING if !page_one => {
                    r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string()
                }
                LISTING if query.get("folder_path").map(String::as_str) == Some("/") => {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                }
                LISTING => {
                    let listed = if arrived.load(Ordering::SeqCst) {
                        after
                    } else {
                        before
                    };
                    serde_json::json!({"status":200,"result":{"files":files(listed),"folders":[]}})
                        .to_string()
                }
                "/api/upload/server" => {
                    format!(r#"{{"status":200,"sess_id":"s1","result":"{origin}/up"}}"#)
                }
                "/up" => {
                    arrived.store(true, Ordering::SeqCst);
                    r#"[{"file_code":"NEW","file_status":"OK"}]"#.to_string()
                }
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), b"x").unwrap();
        let outcome = provider
            .upload(&local.path().to_string_lossy(), &format!("/d/{name}"), None)
            .await;
        let calls = calls.lock().unwrap().clone();
        (outcome, calls)
    }

    /// The upload server ignores `fld_id` and puts the file in the root;
    /// moving it from there with `set_folder` made a root file with the same
    /// name a version of the new one, which then followed it away. The
    /// folder now goes in `to_folder` and nothing moves the file afterwards.
    #[tokio::test]
    async fn upload_names_its_folder_in_to_folder_and_moves_nothing() {
        let (outcome, calls) = upload_into_d("f.txt", &[], &[("f.txt", "NEW")]).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        let upload = calls
            .iter()
            .find(|c| c.starts_with("/up?"))
            .expect("upload");
        assert!(
            upload.contains("name=\"to_folder\"\r\n\r\n7\r\n"),
            "{upload}"
        );
        assert!(!upload.contains("name=\"fld_id\""), "{upload}");
        assert!(
            calls
                .iter()
                .all(|c| !c.contains("set_folder") && !c.contains("file/remove")),
            "{calls:?}"
        );
    }

    /// Where the folder keeps versions the replaced file leaves the listing
    /// on its own and is kept as a version: nothing may remove it, before
    /// the upload (that sent it to the trash) or after.
    #[tokio::test]
    async fn a_replaced_file_kept_as_a_version_is_left_alone() {
        let (outcome, calls) =
            upload_into_d("f.txt", &[("f.txt", "OLD")], &[("f.txt", "NEW")]).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(
            calls.iter().all(|c| !c.contains("file/remove")),
            "{calls:?}"
        );
    }

    /// Where the folder keeps no versions the replaced file is still listed
    /// next to the new one: it is removed, and only once the new one is in.
    #[tokio::test]
    async fn a_replaced_file_still_listed_is_removed_after_the_upload() {
        let (outcome, calls) = upload_into_d(
            "f.txt",
            &[("f.txt", "OLD")],
            &[("f.txt", "OLD"), ("f.txt", "NEW")],
        )
        .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        let upload = calls.iter().position(|c| c.starts_with("/up?")).unwrap();
        let removes: Vec<(usize, &String)> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.contains("file/remove"))
            .collect();
        assert_eq!(removes.len(), 1, "{calls:?}");
        assert!(removes[0].0 > upload, "{calls:?}");
        assert!(removes[0].1.contains("file_code=OLD"), "{calls:?}");
    }

    /// A new file missing from the folder after the upload leaves the old one
    /// as the only copy under the name: it is kept, and the call warns.
    #[tokio::test]
    async fn a_replaced_file_is_kept_when_the_new_one_is_not_listed() {
        let warnings = super::super::CallWarnings::default();
        let (outcome, calls) = warnings
            .scope(upload_into_d(
                "f.txt",
                &[("f.txt", "OLD")],
                &[("f.txt", "OLD")],
            ))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(
            !calls.iter().any(|c| c.contains("file/remove")),
            "{calls:?}"
        );
        let reported = warnings.take();
        assert!(
            reported
                .iter()
                .any(|w| w.contains("/d/f.txt") && w.contains("not in the folder listing")),
            "{reported:?}"
        );
    }

    /// A name the upload stored differently could never be found again under
    /// the one asked for, and every later run uploaded it once more. The
    /// copy goes to the trash and the upload fails, naming both.
    #[tokio::test]
    async fn an_upload_stored_under_another_name_is_trashed_and_fails() {
        let (outcome, calls) = upload_into_d("f.txt", &[], &[("g.txt", "NEW")]).await;
        let Err(ProviderError::InvalidPath(msg)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(msg.contains("/d/f.txt") && msg.contains("'g.txt'"), "{msg}");
        assert!(msg.contains("moved to the FileLu trash"), "{msg}");
        assert!(
            calls
                .iter()
                .any(|c| c.contains("file/remove") && c.contains("file_code=NEW")),
            "{calls:?}"
        );
    }

    /// A name FileLu is known to change is refused before anything is sent.
    #[tokio::test]
    async fn a_name_the_upload_would_change_sends_nothing() {
        let (outcome, calls) = upload_into_d("it's.txt", &[], &[]).await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(ref m)) if m.contains("it's.txt")),
            "{outcome:?}"
        );
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[tokio::test]
    async fn a_file_rename_to_a_name_filelu_would_encode_sends_nothing() {
        let (mut provider, calls) =
            provider_with_cached_tree(&[("/d", "7"), ("/d/a.txt", "AAA")]).await;
        let outcome = provider.rename("/d/a.txt", "/d/a(1).txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(ref m)) if m.contains("HTML entities")),
            "{outcome:?}"
        );
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
        // Moving it into another folder under the same name renames nothing.
        let (mut provider, _) =
            provider_with_cached_tree(&[("/d", "7"), ("/e", "8"), ("/d/it's.txt", "AAA")]).await;
        provider
            .rename("/d/it's.txt", "/e/it's.txt")
            .await
            .expect("a move keeps the name it already has");
    }

    /// Measured on 2026-11-01: each operation changes its own characters.
    #[test]
    fn name_refusal_follows_what_each_operation_changes() {
        use super::NameOp::{FileRename, FolderCreate, Upload};
        for (name, op, refused) in [
            ("it's.txt", Upload, true),
            ("a`b", Upload, true),
            ("a<b>", Upload, true),
            ("a\tb", Upload, true),
            (" lead", Upload, true),
            ("trail ", Upload, true),
            ("a(1).txt", Upload, false),
            ("a\"b", Upload, false),
            ("a(1).txt", FileRename, true),
            ("a\"b", FileRename, true),
            ("it's.txt", FileRename, true),
            ("a`b", FileRename, false),
            (" lead", FileRename, false),
            ("smile\u{1F600}", Upload, true),
            ("smile\u{1F600}", FileRename, true),
            ("smile\u{1F600}", FolderCreate, true),
            ("it's (1)", FolderCreate, false),
            ("a&b!#$%+,;=@[]^{}~|:*?é漢.txt", Upload, false),
            ("a&b!#$%+,;=@[]^{}~|:*?é漢.txt", FileRename, false),
        ] {
            assert_eq!(
                filelu_name_refusal(name, op).is_some(),
                refused,
                "{name:?} through {op:?}"
            );
        }
    }

    #[tokio::test]
    async fn mkdir_refuses_a_name_filelu_would_change() {
        let (mut provider, calls) = provider_with_cached_tree(&[("/d", "7")]).await;
        let outcome = provider.mkdir("/d/x\u{1F600}").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(_))),
            "{outcome:?}"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| !c.contains("folder/create")),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// The v2 `folder/rename` looks the parent up among the top-level folders
    /// only, so below the second level it failed for every folder. A folder
    /// is renamed by its id at any depth.
    #[tokio::test]
    async fn a_deep_folder_is_renamed_by_its_id() {
        let (mut provider, calls) =
            provider_with_cached_tree(&[("/a", "5"), ("/a/b", "6"), ("/a/b/c", "7")]).await;
        provider.rename("/a/b/c", "/a/b/z").await.expect("rename");
        assert_eq!(
            *calls.lock().unwrap(),
            ["/api/folder/rename?fld_id=7&name=z"]
        );
    }

    /// A provider whose trash (`files/deleted`) holds `trash` as
    /// `(name, file_code)`, with the folder `/d` (fld 7) cached, which holds
    /// `a.txt` (`MINE`).
    async fn provider_with_trash(
        trash: &'static [(&'static str, &'static str)],
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (mut provider, calls) = provider_against(move |_, path, query| match path {
            "/api/files/deleted" => serde_json::json!({
                "status": 200,
                "result": trash
                    .iter()
                    .map(|(n, c)| serde_json::json!({"name": n, "file_code": c, "deleted_ago_hours": "0"}))
                    .collect::<Vec<_>>()
            })
            .to_string(),
            LISTING if query["folder_path"] == "/" => {
                r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#.into()
            }
            LISTING => r#"{"status":200,"result":{"files":[{"name":"a.txt","file_code":"MINE"}],"folders":[]}}"#.into(),
            _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
        })
        .await;
        provider.path_cache.insert(
            "/d".to_string(),
            CacheEntry {
                is_dir: true,
                fld_id: 7,
                fld_token: None,
                file_code: String::new(),
                size: 0,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            },
        );
        (provider, calls)
    }

    fn purged(calls: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("permanent_delete"))
            .cloned()
            .collect()
    }

    /// The trash lists files by name only, with no folder. The code this
    /// session trashed the path under names the right `a.txt`.
    #[tokio::test]
    async fn delete_permanent_purges_the_code_this_session_trashed() {
        let (mut provider, calls) =
            provider_with_trash(&[("a.txt", "OTHER"), ("a.txt", "MINE")]).await;
        provider
            .trashed_codes
            .insert("/d/a.txt".to_string(), "MINE".to_string());
        assert!(provider.delete_permanent("/d/a.txt").await.unwrap());
        assert_eq!(
            purged(&calls),
            ["/api/file/permanent_delete?file_code=MINE"]
        );
        assert!(!provider.trashed_codes.contains_key("/d/a.txt"));
    }

    /// The trash names no folder, so without a recorded code nothing is
    /// purged, not even the only trashed file with the name: it can come
    /// from another folder.
    #[tokio::test]
    async fn delete_permanent_never_purges_by_name_alone() {
        let unique: &'static [(&str, &str)] = &[("a.txt", "ONLY")];
        let shared: &'static [(&str, &str)] = &[("a.txt", "ONE"), ("a.txt", "TWO")];
        for trash in [unique, shared] {
            let (mut provider, calls) = provider_with_trash(trash).await;
            assert!(!provider.delete_permanent("/d/a.txt").await.unwrap());
            assert!(purged(&calls).is_empty(), "{:?}", calls.lock().unwrap());
        }
    }

    /// The identity taken before the delete is the file code; the purge after
    /// it removes the trashed file with that code and that name, and only it.
    #[tokio::test]
    async fn the_identity_captured_before_a_delete_names_the_purge() {
        let (mut provider, calls) =
            provider_with_trash(&[("a.txt", "OTHER"), ("a.txt", "MINE"), ("b.txt", "B")]).await;
        provider.path_cache.insert(
            "/d/a.txt".to_string(),
            CacheEntry {
                is_dir: false,
                fld_id: 7,
                fld_token: None,
                file_code: "MINE".to_string(),
                size: 1,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            },
        );
        let identities = provider
            .capture_trash_identities(&["/d/a.txt".to_string(), "/d".to_string()])
            .await;
        assert!(
            matches!(identities[0], Ok(Some(ref c)) if c == "MINE"),
            "{identities:?}"
        );
        assert!(matches!(identities[1], Ok(None)), "{identities:?}");

        assert!(provider
            .delete_permanent_with_identity("/d/a.txt", Some("MINE"))
            .await
            .unwrap());
        assert_eq!(
            purged(&calls),
            ["/api/file/permanent_delete?file_code=MINE"]
        );

        // A code the trash lists under another name is not this path's file.
        assert!(!provider
            .delete_permanent_with_identity("/d/a.txt", Some("B"))
            .await
            .unwrap());
        assert_eq!(purged(&calls).len(), 1, "{:?}", calls.lock().unwrap());
    }

    /// A recorded code no longer in the trash (restored, or purged on the
    /// site) purges nothing, not another file with the same name.
    #[tokio::test]
    async fn delete_permanent_ignores_a_recorded_code_gone_from_the_trash() {
        let (mut provider, calls) = provider_with_trash(&[("a.txt", "SOMEONE")]).await;
        provider
            .trashed_codes
            .insert("/d/a.txt".to_string(), "MINE".to_string());
        assert!(!provider.delete_permanent("/d/a.txt").await.unwrap());
        assert!(purged(&calls).is_empty(), "{:?}", calls.lock().unwrap());
    }

    #[test]
    fn md5_is_read_from_the_hash_only_with_a_known_suffix() {
        let md5 = "73b6231c2379602a2266fbb0b94e9f30";
        let hash = format!("{md5}2629426");
        assert_eq!(
            md5_from_filelu_hash(&hash, &[2629426, 10]).as_deref(),
            Some(md5)
        );
        assert_eq!(
            md5_from_filelu_hash(&hash, &[10, 2629426]).as_deref(),
            Some(md5)
        );
        assert_eq!(
            md5_from_filelu_hash(&format!("{}0", md5.to_uppercase()), &[0]).as_deref(),
            Some(md5),
            "a digest is reported in lowercase"
        );
        for (hash, suffixes) in [
            (hash.as_str(), &[1u64][..]),   // a suffix nobody expects
            (md5, &[0][..]),                // no suffix at all
            ("73b6231c2379602a", &[0][..]), // too short
            ("z3b6231c2379602a2266fbb0b94e9f302629426", &[2629426][..]),
            ("73b6231c2379602a2266fbb0b94e9f30-2629426", &[2629426][..]),
        ] {
            assert_eq!(md5_from_filelu_hash(hash, suffixes), None, "{hash}");
        }
    }

    /// `checksum` answers from the listed hash, guarded by the folder id the
    /// listing put after it, and with nothing rather than a guess otherwise.
    #[tokio::test]
    async fn checksum_reports_the_md5_of_a_listed_file() {
        let (mut provider, _) = provider_with_cached_tree(&[("/d", "7")]).await;
        for (hash, expected) in [
            (
                "73b6231c2379602a2266fbb0b94e9f307",
                Some("73b6231c2379602a2266fbb0b94e9f30"),
            ),
            ("73b6231c2379602a2266fbb0b94e9f3099", None),
        ] {
            provider.path_cache.insert(
                "/d/f.bin".to_string(),
                CacheEntry {
                    is_dir: false,
                    fld_id: 7,
                    fld_token: None,
                    file_code: "F".to_string(),
                    size: 3,
                    modified: None,
                    hash: Some(hash.to_string()),
                    read_at: Instant::now(),
                },
            );
            let sums = provider.checksum("/d/f.bin").await.unwrap();
            assert_eq!(sums.get("md5").map(String::as_str), expected, "{hash}");
        }
        assert!(provider.supports_checksum());
    }

    /// The listing by folder id is documented without the hash: it comes with
    /// the sizes, from `file/list` and, for the root, from `file/info`.
    #[tokio::test]
    async fn a_hash_that_comes_with_the_sizes_is_the_checksum() {
        const MD5: &str = "73b6231c2379602a2266fbb0b94e9f30";
        let (mut provider, _) = raw_provider_against(|_, path, query| {
            let folder = query.get("fld_id").map_or("", String::as_str);
            let result = match (path, folder) {
                ("/api/file/info", _) => serde_json::json!([
                    {"filecode": "ROOT", "size": 3, "hash": format!("{MD5}3")}]),
                ("/api/folder/list", "0") => serde_json::json!({"total_files": 1,
                    "folders": [{"name": "d", "fld_id": 7}],
                    "files": [{"name": "f.bin", "file_code": "ROOT", "fld_id": 0}]}),
                ("/api/folder/list", _) => serde_json::json!({"total_files": 1, "folders": [],
                    "files": [{"name": "f.bin", "file_code": "F", "fld_id": 7}]}),
                _ => serde_json::json!({"files": [{"name": "f.bin", "file_code": "F",
                    "fld_id": 7, "size": 3, "hash": format!("{MD5}7")}]}),
            };
            serde_json::json!({"status": 200, "result": result}).to_string()
        })
        .await;
        for path in ["/d/f.bin", "/f.bin"] {
            let sums = provider.checksum(path).await.unwrap();
            assert_eq!(sums.get("md5").map(String::as_str), Some(MD5), "{path}");
        }
    }

    /// A download of a file that is not there names its path and says
    /// NotFound.
    #[tokio::test]
    async fn a_missing_file_is_not_found_with_its_path() {
        let (mut provider, calls) = provider_with_cached_tree(&[("/d", "7")]).await;
        let outcome = provider.download_to_bytes("/d/missing.bin").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(ref p)) if p == "/d/missing.bin"),
            "{outcome:?}"
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    /// A remote upload succeeds only after an HTTP success with a real code.
    /// Refused or malformed responses must not echo the submitted private URL.
    #[tokio::test]
    async fn remote_url_upload_requires_acknowledgement_without_exposing_url() {
        const PRIVATE_URL: &str =
            "https://fixture-user:fixture-password@example.invalid/private-token";
        for (response, expected) in [
            (r#"[{"file_code":"NEW"}]"#, "success"),
            ("[]", "missing"),
            ("[{}]", "missing"),
            (r#"[{"file_code":""}]"#, "missing"),
            (r#"[{"file_code":"   "}]"#, "missing"),
            (r#"[{"file_code":null}]"#, "missing"),
            (
                r#"[{"file_code":{"url":"https://fixture-user:fixture-password@example.invalid/private-token"}}]"#,
                "parse",
            ),
            (
                r#"{"echo":"https://fixture-user:fixture-password@example.invalid/private-token"}"#,
                "parse",
            ),
            (
                r#"!403 [{"file_code":"NEW","url":"https://fixture-user:fixture-password@example.invalid/private-token"}]"#,
                "refused",
            ),
            (
                r#"!503 {"echo":"https://fixture-user:fixture-password@example.invalid/private-token"}"#,
                "uncertain",
            ),
        ] {
            let (mut provider, calls) = provider_against(move |_, path, query| {
                if path == LISTING {
                    return r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#.into();
                }
                assert_eq!(path, "/api/upload/url");
                assert_eq!(query.get("url").map(String::as_str), Some(PRIVATE_URL));
                assert_eq!(query.get("fld_id").map(String::as_str), Some("7"));
                response.into()
            })
            .await;
            provider.path_cache.insert(
                "/d".into(),
                CacheEntry {
                    is_dir: true,
                    fld_id: 7,
                    fld_token: None,
                    file_code: String::new(),
                    size: 0,
                    modified: None,
                    hash: None,
                    read_at: Instant::now(),
                },
            );
            let outcome = provider.remote_url_upload(PRIVATE_URL, "/d").await;
            if expected == "success" {
                assert_eq!(outcome.unwrap(), "NEW");
                assert!(!provider.path_cache.contains_key("/d"));
            } else {
                let error = outcome.expect_err(expected);
                match expected {
                    "parse" => assert!(
                        matches!(&error, ProviderError::ParseError(message) if message.contains("line") && message.contains("column")),
                        "{error:?}"
                    ),
                    "missing" => assert!(
                        matches!(&error, ProviderError::ServerError(message) if message.contains("no file code")),
                        "{error:?}"
                    ),
                    "refused" => assert!(
                        matches!(&error, ProviderError::ServerError(message) if message.contains("403")),
                        "{error:?}"
                    ),
                    "uncertain" => assert!(
                        matches!(&error, ProviderError::ServerError(message) if message.contains("may have completed")),
                        "{error:?}"
                    ),
                    _ => unreachable!(),
                }
                let message = error.to_string();
                for secret in [
                    PRIVATE_URL,
                    "fixture-user",
                    "fixture-password",
                    "private-token",
                ] {
                    assert!(!message.contains(secret), "{expected}: {message}");
                }
                assert!(provider.path_cache.contains_key("/d"));
            }
            assert_eq!(
                calls.lock().unwrap().len(),
                1,
                "no uncertain mutation replay"
            );
        }
    }

    /// A source may vanish between the lookup and the change: the refusal is
    /// an error, sent once, without the server's text.
    #[tokio::test]
    async fn a_refused_change_is_sent_once_and_shows_no_server_text() {
        let (mut provider, calls) = raw_provider_against(|_, _, _| {
            r#"{"status":404,"msg":"private-response-secret"}"#.to_string()
        })
        .await;
        let entry = CacheEntry {
            is_dir: false,
            fld_id: 7,
            fld_token: None,
            file_code: "GONE".to_string(),
            size: 1,
            modified: None,
            hash: None,
            read_at: Instant::now(),
        };
        for outcome in [
            provider.move_entry(&entry, "/d/missing.bin", "/").await,
            provider
                .rename_entry(&entry, "/d/missing.bin", "new.bin")
                .await,
        ] {
            let error = outcome.expect_err("the change was refused");
            assert!(
                matches!(&error, ProviderError::ServerError(m) if m == "FileLu mutation returned API error 404"),
                "{error:?}"
            );
        }
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    /// A replace renames the file at the destination aside, under a name that
    /// embeds the destination's, before it moves the source in. A destination
    /// name FileLu's rename would change is refused before that first step.
    #[tokio::test]
    async fn a_replace_onto_a_name_filelu_would_encode_changes_nothing() {
        let (mut provider, calls) = provider_with_cached_tree(&[
            ("/d", "7"),
            ("/d/new.txt", "NEW"),
            ("/d/a(1).txt", "OLD"),
        ])
        .await;
        let outcome = provider.replace("/d/new.txt", "/d/a(1).txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(ref m)) if m.contains("HTML entities")),
            "{outcome:?}"
        );
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A clone in the open encrypted folder is asked for by the name on the
    /// server, and gets one that is encrypted too: `<name>_copy` put on the
    /// ciphertext is a name the overlay cannot read, and the copy would not
    /// be in the folder it shows.
    #[tokio::test]
    async fn a_clone_in_the_open_encrypted_folder_has_an_encrypted_name() {
        use crate::crypt_overlay_provider::{
            physical_write_path, CryptOverlayProvider, OverlayKeys,
        };
        use tauri::Manager;
        let keys = || OverlayKeys::AeroCrypt {
            master_key: [7; 32],
            config: crate::aerocrypt::overlay::OverlayConfig::v3_bootstrap([9; 32]),
        };
        let unused = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        let mut names = CryptOverlayProvider::new(Box::new(unused), keys(), "/v");
        let mut on_server = Vec::new();
        for path in ["/v/secret.txt", "/v/secret_copy.txt"] {
            let wire = physical_write_path(&mut names, path, false).await.unwrap();
            assert!(!wire.contains("secret"), "setup: {wire}");
            on_server.push(wire.strip_prefix("/v/").unwrap().to_string());
        }
        let source = on_server[0].clone();
        let (provider, calls) = provider_against(move |_, path, query| {
            if path.ends_with("/file/clone") {
                return r#"{"status":200,"result":{"filecode":"NEW"}}"#.into();
            }
            if path != LISTING {
                return r#"{"status":200,"msg":"OK"}"#.into();
            }
            let (files, folders) = match query.get("folder_path").map(String::as_str) {
                Some("/v") => (
                    serde_json::json!([{"name": source, "file_code": "SRC"}]),
                    serde_json::json!([]),
                ),
                _ => (
                    serde_json::json!([]),
                    serde_json::json!([{"name": "v", "fld_id": 7}]),
                ),
            };
            serde_json::json!({"status": 200, "msg": "OK",
                "result": {"files": files, "folders": folders}})
            .to_string()
        })
        .await;
        let state = crate::provider_commands::ProviderState::new();
        *state.provider.lock().await = Some(Box::new(CryptOverlayProvider::new(
            Box::new(provider),
            keys(),
            "/v",
        )));
        let app = tauri::test::mock_app();
        app.manage(state);
        crate::provider_commands::filelu_clone_file(app.state(), "/v/secret.txt".into(), None)
            .await
            .expect("the file was not found by its name on the server");
        let seen = calls.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|call| call == "/api/file/clone?file_code=SRC"),
            "{seen:?}"
        );
        let renamed: Vec<_> = seen.iter().filter(|c| c.contains("/file/rename")).collect();
        assert_eq!(
            renamed,
            [&format!(
                "/api/file/rename?file_code=NEW&name={}",
                on_server[1]
            )],
            "{seen:?}"
        );
    }

    /// Both copies rename the clone with FileLu's file rename, so a name it
    /// would change is refused before the clone exists.
    #[tokio::test]
    async fn a_copy_to_a_name_filelu_would_encode_clones_nothing() {
        let (mut provider, calls) =
            provider_with_cached_tree(&[("/d", "7"), ("/d/a.txt", "AAA")]).await;
        let outcome = provider.server_side_copy("/d/a.txt", "/d/a(1).txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(ref m)) if m.contains("HTML entities")),
            "{outcome:?}"
        );
        let (mut provider, clone_calls) =
            provider_with_cached_tree(&[("/d", "7"), ("/d/it's.txt", "BBB")]).await;
        let outcome = provider
            .clone_file("/d/it's.txt", &FileLuProvider::clone_names("it's.txt"))
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(ref m)) if m.contains("it's_copy.txt")),
            "{outcome:?}"
        );
        for calls in [calls, clone_calls] {
            {
                let seen_calls = calls.lock().unwrap().clone();
                assert!(seen_calls.is_empty(), "{:?}", seen_calls);
            }
        }
    }

    /// The clone is made, then FileLu refuses its folder or every name it is
    /// given: neither copy says that it is done, and the error carries the code
    /// of the copy left on the server. It is not one that is tried again.
    #[tokio::test]
    async fn a_clone_left_without_its_name_or_folder_is_an_error_with_its_code() {
        for refused in ["/file/rename", "/file/set_folder"] {
            for by_command in [true, false] {
                let (mut provider, calls) = provider_against(move |_, path, query| {
                    if path.ends_with("/file/clone") {
                        return r#"{"status":200,"result":{"filecode":"STRAY7"}}"#.into();
                    }
                    if path.ends_with(refused) {
                        return r#"{"status":403,"msg":"denied"}"#.into();
                    }
                    if path != LISTING {
                        return r#"{"status":200,"msg":"OK"}"#.into();
                    }
                    let (files, folders) = match query.get("folder_path").map(String::as_str) {
                        Some("/v") => (
                            serde_json::json!([{"name": "a.txt", "file_code": "SRC"}]),
                            serde_json::json!([]),
                        ),
                        _ => (
                            serde_json::json!([]),
                            serde_json::json!([{"name": "v", "fld_id": 7}]),
                        ),
                    };
                    serde_json::json!({"status": 200, "msg": "OK",
                        "result": {"files": files, "folders": folders}})
                    .to_string()
                })
                .await;
                let names = FileLuProvider::clone_names("a.txt");
                let outcome = if by_command {
                    provider.clone_file("/v/a.txt", &names).await.map(drop)
                } else {
                    provider.server_side_copy("/v/a.txt", "/v/b.txt").await
                };
                let error = outcome.expect_err("a copy with no name was called done");
                assert!(error.to_string().contains("STRAY7"), "{error}");
                assert!(!error.is_recoverable(), "{error:?}");
                let seen = calls.lock().unwrap().clone();
                let count = |call: &str| seen.iter().filter(|c| c.contains(call)).count();
                assert_eq!(count("/file/clone"), 1, "{seen:?}");
                if by_command && refused == "/file/rename" {
                    assert_eq!(count("/file/rename"), names.len(), "{seen:?}");
                }
            }
        }
    }

    /// A refused clone, and a 200 with no file code, are not a completed copy.
    /// The error stays on the status. It does not carry the response text.
    #[tokio::test]
    async fn a_clone_without_an_acknowledgement_or_file_code_is_not_a_copy() {
        let (mut provider, calls) = provider_with_cached_tree_refusing(
            &[("/d", "7"), ("/d/a.txt", "AAA")],
            "/api/file/clone",
        )
        .await;
        let outcome = provider.server_side_copy("/d/a.txt", "/d/b.txt").await;
        let message = match &outcome {
            Err(ProviderError::ServerError(message)) => message.clone(),
            other => panic!("refused clone must fail: {other:?}"),
        };
        assert!(message.contains("not acknowledged"), "{message}");
        assert!(!message.contains("denied"), "{message}");
        let seen = calls.lock().unwrap().clone();
        assert!(
            seen.iter().any(|call| call.contains("/api/file/clone")),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .all(|call| !call.contains("set_folder") && !call.contains("/api/file/rename")),
            "{seen:?}"
        );

        let (mut provider, calls) =
            provider_with_cached_tree(&[("/d", "7"), ("/d/a.txt", "AAA")]).await;
        let outcome = provider.server_side_copy("/d/a.txt", "/d/b.txt").await;
        let message = match &outcome {
            Err(ProviderError::ServerError(message)) => message.clone(),
            other => panic!("a clone with no file code must fail: {other:?}"),
        };
        assert!(message.contains("no file code"), "{message}");
        assert!(!message.contains("OK"), "{message}");
        let seen = calls.lock().unwrap().clone();
        assert!(
            seen.iter()
                .all(|call| !call.contains("set_folder") && !call.contains("/api/file/rename")),
            "{seen:?}"
        );
    }

    /// An invalid destination must not leave a new clone next to the source.
    #[tokio::test]
    async fn copy_preflight_rejects_destination_lookup_failures_before_clone() {
        for case in ["missing", "listing-failed", "not-directory"] {
            let (mut provider, calls) = provider_against(move |_, path, _| {
                if path.ends_with("/file/clone") {
                    return r#"{"status":200,"result":{"filecode":"STRAY"}}"#.into();
                }
                match case {
                    "listing-failed" => r#"!403 {"status":403,"msg":"listing refused"}"#.into(),
                    "not-directory" => r#"{"status":200,"result":{"files":[{"name":"dest","file_code":"OCCUPANT"}],"folders":[]}}"#.into(),
                    _ => r#"{"status":200,"result":{"files":[],"folders":[]}}"#.into(),
                }
            }).await;
            provider.path_cache.insert(
                "/source.txt".into(),
                CacheEntry {
                    is_dir: false,
                    fld_id: 0,
                    fld_token: None,
                    file_code: "SRC".into(),
                    size: 1,
                    modified: None,
                    hash: None,
                    read_at: Instant::now(),
                },
            );
            let result = provider
                .server_side_copy("/source.txt", "/dest/copy.txt")
                .await;
            match case {
                "missing" => assert!(
                    matches!(result, Err(ProviderError::NotFound(_))),
                    "{result:?}"
                ),
                "listing-failed" => assert!(
                    matches!(result, Err(ProviderError::ServerError(_))),
                    "{result:?}"
                ),
                "not-directory" => assert!(
                    matches!(result, Err(ProviderError::InvalidPath(_))),
                    "{result:?}"
                ),
                _ => unreachable!(),
            }
            {
                let seen_calls = calls.lock().unwrap().clone();
                assert!(
                    seen_calls.is_empty(),
                    "{case}: no clone/move/rename before destination verification: {:?}",
                    seen_calls
                );
            }
        }
    }

    /// A capped destination listing cannot authorize the clone either.
    #[tokio::test]
    async fn copy_preflight_rejects_capped_destination_without_mutation() {
        use std::sync::atomic::Ordering;
        {
            let mut f = cap_fixture().await;
            f.provider.path_cache.insert(
                "/source.txt".into(),
                CacheEntry {
                    is_dir: false,
                    fld_id: 0,
                    fld_token: None,
                    file_code: "SRC".into(),
                    size: 1,
                    modified: None,
                    hash: None,
                    read_at: Instant::now(),
                },
            );
            let result = f
                .provider
                .server_side_copy("/source.txt", "/big/not-in-prefix/copy.txt")
                .await;
            f.server.abort();
            assert!(
                f.cap_reads.load(Ordering::SeqCst) > 0,
                "destination lookup must reach the cap"
            );
            assert!(
                matches!(result, Err(ProviderError::ParseError(_))),
                "{result:?}"
            );
            assert_eq!(
                f.writes.load(Ordering::SeqCst),
                0,
                "no clone/move/rename after uncertain lookup"
            );
        }
    }

    /// A documented clone object, and a result array, both name the copy.
    /// `set_folder` and `rename` then use that code.
    #[tokio::test]
    async fn a_documented_clone_is_moved_and_renamed_with_its_file_code() {
        for (label, body) in [
            ("object", r#"{"status":200,"result":{"filecode":"CLONE"}}"#),
            (
                "array",
                r#"{"status":200,"result":[{"file_code":"CLONE"}]}"#,
            ),
        ] {
            let (mut provider, calls) = provider_against(move |_, path, _| {
                if path.ends_with("/file/clone") {
                    body.to_string()
                } else if path == LISTING {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                } else {
                    r#"{"status":200,"msg":"OK"}"#.to_string()
                }
            })
            .await;
            provider.path_cache.insert(
                "/d".to_string(),
                CacheEntry {
                    is_dir: true,
                    fld_id: 7,
                    fld_token: None,
                    file_code: String::new(),
                    size: 0,
                    modified: None,
                    hash: None,
                    read_at: Instant::now(),
                },
            );
            provider.path_cache.insert(
                "/d/a.txt".to_string(),
                CacheEntry {
                    is_dir: false,
                    fld_id: 0,
                    fld_token: None,
                    file_code: "AAA".to_string(),
                    size: 0,
                    modified: None,
                    hash: None,
                    read_at: Instant::now(),
                },
            );
            let outcome = provider.server_side_copy("/d/a.txt", "/d/b.txt").await;
            assert!(outcome.is_ok(), "{label}: {outcome:?}");
            let seen = calls.lock().unwrap().clone();
            assert!(
                seen.iter()
                    .any(|call| { call.contains("/file/clone") && call.contains("file_code=AAA") }),
                "{label}: {seen:?}"
            );
            assert!(
                seen.iter().any(|call| {
                    call.contains("set_folder")
                        && call.contains("file_code=CLONE")
                        && call.contains("fld_id=7")
                }),
                "{label}: {seen:?}"
            );
            assert!(
                seen.iter().any(|call| {
                    call.contains("/file/rename")
                        && call.contains("file_code=CLONE")
                        && call.contains("name=b.txt")
                }),
                "{label}: {seen:?}"
            );
        }
    }

    /// The documented object and the array element are the same code. A
    /// missing status, a failed HTTP call, or an empty code is not a copy,
    /// and the error does not repeat the fixture text.
    #[test]
    fn a_clone_code_comes_from_a_result_object_or_the_first_array_element() {
        let object = serde_json::json!({
            "status": 200,
            "result": {"filecode": "ABC", "url": "https://filelu.com/ABC"}
        });
        let ack = filelu_clone_from_body(true, &object).unwrap();
        assert_eq!(ack.code, "ABC");
        assert_eq!(ack.url.as_deref(), Some("https://filelu.com/ABC"));

        let array = serde_json::json!({
            "status": 200,
            "result": [{"file_code": "DEF"}]
        });
        let ack = filelu_clone_from_body(true, &array).unwrap();
        assert_eq!(ack.code, "DEF");
        assert!(ack.url.is_none());

        let object_file_code = serde_json::json!({
            "status": 200,
            "result": {"file_code": "JKL"}
        });
        assert_eq!(
            filelu_clone_from_body(true, &object_file_code)
                .unwrap()
                .code,
            "JKL"
        );

        let cases = [
            (
                false,
                serde_json::json!({"status":200,"result":{"filecode":"ABC"},"msg":"secret"}),
                "not acknowledged",
                "secret",
            ),
            (
                true,
                serde_json::json!([{"file_code":"GHI"}]),
                "not acknowledged",
                "GHI",
            ),
            (
                true,
                serde_json::json!({"result":{"filecode":"ABC"},"msg":"OK"}),
                "not acknowledged",
                "OK",
            ),
            (
                true,
                serde_json::json!({"status":200,"result":{"filecode":""},"msg":"OK"}),
                "no file code",
                "OK",
            ),
            (
                true,
                serde_json::json!({"status":200,"msg":"OK"}),
                "no file code",
                "OK",
            ),
        ];
        for (http_success, body, needle, absent) in cases {
            let message = match filelu_clone_from_body(http_success, &body) {
                Err(ProviderError::ServerError(message)) => message,
                Err(error) => panic!("clone must fail as a server error: {error}"),
                Ok(_) => panic!("clone must fail"),
            };
            assert!(message.contains(needle), "{message}");
            assert!(!message.contains(absent), "{message}");
        }
    }

    /// The trash record of a path that left the trash is dropped, not kept
    /// for the rest of the session.
    #[tokio::test]
    async fn a_trash_record_gone_from_the_trash_is_dropped() {
        let (mut provider, _) = provider_with_trash(&[("a.txt", "SOMEONE")]).await;
        provider
            .trashed_codes
            .insert("/d/a.txt".to_string(), "MINE".to_string());
        assert!(!provider.delete_permanent("/d/a.txt").await.unwrap());
        assert!(!provider.trashed_codes.contains_key("/d/a.txt"));
    }

    /// An upload whose folder cannot be read back afterwards succeeded: the
    /// file is stored, and an error would make a retry upload it again. What
    /// is left unchecked reaches the call's warnings, which the CLI and MCP
    /// show. The log line `warn_user` also writes, for the GUI, is not
    /// asserted: a subscriber captured in this parallel suite missed the line
    /// in 9 of 40 runs, while the call's warnings had it every time.
    #[tokio::test]
    async fn an_upload_whose_folder_cannot_be_read_back_still_succeeds_and_warns() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let arrived = std::sync::Arc::new(AtomicBool::new(false));
        let (mut provider, _) = provider_against(move |origin, path, query| {
            let root = query.get("folder_path").map(String::as_str) == Some("/");
            match path {
                LISTING if root => {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                }
                LISTING if arrived.load(Ordering::SeqCst) => {
                    r#"{"status":500,"msg":"denied"}"#.to_string()
                }
                LISTING => {
                    r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"OLD"}],"folders":[]}}"#
                        .to_string()
                }
                "/api/upload/server" => {
                    format!(r#"{{"status":200,"sess_id":"s1","result":"{origin}/up"}}"#)
                }
                "/up" => {
                    arrived.store(true, Ordering::SeqCst);
                    r#"[{"file_code":"NEW","file_status":"OK"}]"#.to_string()
                }
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), b"x").unwrap();
        let warnings = super::super::CallWarnings::default();
        let outcome = warnings
            .scope(provider.upload(&local.path().to_string_lossy(), "/d/f.txt", None))
            .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        let reported = warnings.take();
        assert!(
            reported
                .iter()
                .any(|w| w.contains("/d/f.txt") && w.contains("could not be read back")),
            "{reported:?}"
        );
    }

    /// An upload server refusal quoting the request (a bare key in its
    /// message) is reported by its status and length, never its text, and
    /// no upload is sent.
    #[tokio::test]
    async fn an_upload_server_refusal_never_shows_its_message() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let sent = std::sync::Arc::new(AtomicBool::new(false));
        let seen = std::sync::Arc::clone(&sent);
        let (mut provider, _) = provider_against(move |_origin, path, query| {
            let root = query.get("folder_path").map(String::as_str) == Some("/");
            match path {
                LISTING if root => {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                }
                LISTING => r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string(),
                "/api/upload/server" => {
                    r#"{"status":403,"msg":"bad request key=x BAREKEY0SECRET9 refused"}"#
                        .to_string()
                }
                "/up" => {
                    seen.store(true, Ordering::SeqCst);
                    "[]".to_string()
                }
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), b"x").unwrap();
        let outcome = provider
            .upload(&local.path().to_string_lossy(), "/d/f.txt", None)
            .await;
        assert!(
            matches!(&outcome, Err(ProviderError::ServerError(m))
                if m.contains("Upload server error 403") && m.contains("not shown")
                    && !m.contains("BAREKEY0SECRET9")),
            "{outcome:?}"
        );
        assert!(!sent.load(Ordering::SeqCst));
    }

    /// What the versions fixture does once a version is deleted.
    #[derive(Clone, Copy, PartialEq)]
    enum AfterDelete {
        /// The version leaves the listing.
        Removes,
        /// The listing still holds it.
        KeepsIt,
        /// The listing answers without its `versions` key.
        DropsTheKey,
        /// The listing fails.
        FailsToList,
    }

    /// `/d/f.txt` (current code `CUR`) with the earlier versions `V2` and
    /// `V1`, as `file/versions` listed them on 2026-11-01. `version_delete`
    /// answers as `after_delete` says. Returns the
    /// provider and the calls, as [`provider_against`] records them.
    async fn provider_with_versions(
        after_delete: AfterDelete,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_with_versions_answer(after_delete, None).await
    }

    /// [`provider_with_versions`]. When `mutation_failure` is set,
    /// `version_restore` and `version_delete` answer with that HTTP status
    /// instead of OK.
    async fn provider_with_versions_answer(
        after_delete: AfterDelete,
        mutation_failure: Option<u16>,
    ) -> (
        FileLuProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let versions = std::sync::Arc::new(std::sync::Mutex::new(vec!["V2", "V1"]));
        let deleted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // A restore makes the version the current file under its own code
        // (V1, with its own upload time), as FileLu does.
        let restored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        provider_against(move |origin, path, query| {
            let deleted_now = deleted.load(std::sync::atomic::Ordering::SeqCst);
            let restored_now = restored.load(std::sync::atomic::Ordering::SeqCst);
            let root = query.get("folder_path").map(String::as_str) == Some("/");
            let page_one = query.get("page").is_none_or(|p| p == "1");
            match path {
                LISTING if !page_one => {
                    r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string()
                }
                LISTING if root => {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                }
                LISTING if restored_now => {
                    r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"V1","size":9,"uploaded":"2026-11-01 11:31:51"}],"folders":[]}}"#
                        .to_string()
                }
                LISTING => {
                    r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"CUR","size":9,"uploaded":"2026-11-01 11:32:01"}],"folders":[]}}"#
                        .to_string()
                }
                "/api/file/versions" if query.get("file_code").map(String::as_str) == Some("V1") => {
                    r#"{"status":200,"msg":"OK","result":{"versions":[],"file_code":"V1","keep":10,"days":30}}"#
                        .to_string()
                }
                "/api/file/versions"
                    if deleted_now && after_delete == AfterDelete::FailsToList =>
                {
                    "!403 denied".to_string()
                }
                "/api/file/versions"
                    if deleted_now && after_delete == AfterDelete::DropsTheKey =>
                {
                    r#"{"status":200,"msg":"OK","result":{"file_code":"CUR"}}"#.to_string()
                }
                "/api/file/versions" if query.get("file_code").map(String::as_str) == Some("CUR") => {
                    let listed: Vec<_> = versions
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|code| {
                            let n = &code[1..];
                            serde_json::json!({"code": code, "version": n.parse::<u32>().unwrap(),
                                "size": 9, "source": "API",
                                "uploaded": format!("2026-11-01 11:31:5{n}"),
                                "replaced": "2026-11-01 11:32:01"})
                        })
                        .collect();
                    serde_json::json!({"status":200,"msg":"OK","result":{"versions":listed,
                        "file_code":"CUR","keep":10,"days":30}})
                    .to_string()
                }
                "/api/file/direct_link" => format!(
                    r#"{{"status":200,"result":{{"url":"{origin}/blob/{}"}}}}"#,
                    query.get("file_code").cloned().unwrap_or_default()
                ),
                "/blob/V1" => "VERSION-1".to_string(),
                "/blob/CUR" => "!404 gone".to_string(),
                "/blob/V2" => "!403 denied".to_string(),
                "/api/file/version_restore" => {
                    if let Some(status) = mutation_failure {
                        format!("!{status} lost")
                    } else {
                        restored.store(true, std::sync::atomic::Ordering::SeqCst);
                        r#"{"status":200,"msg":"OK"}"#.to_string()
                    }
                }
                "/api/file/version_delete" => {
                    if let Some(status) = mutation_failure {
                        format!("!{status} lost")
                    } else {
                        deleted.store(true, std::sync::atomic::Ordering::SeqCst);
                        if after_delete != AfterDelete::KeepsIt {
                            let code = query.get("version_code").cloned().unwrap_or_default();
                            versions.lock().unwrap().retain(|v| *v != code);
                        }
                        r#"{"status":200,"msg":"OK"}"#.to_string()
                    }
                }
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await
    }

    /// The `file/versions` answer is read up to the listing cap, and its
    /// errors carry the status, never the body: an error page can echo the
    /// request with its API key, and a restore's readback shows the error.
    #[tokio::test]
    async fn a_versions_answer_is_bounded_and_its_errors_show_no_body() {
        for (answer, shown) in [
            (
                "!500 GET /api/file/versions?key=ECHO-SECRET".to_string(),
                "HTTP 500",
            ),
            (
                " ".repeat(super::super::VERSION_LISTING_MAX_BYTES as usize + 1),
                "MB",
            ),
        ] {
            let (mut provider, _) = provider_against(move |_, path, query| match path {
                LISTING if query.get("folder_path").map(String::as_str) == Some("/") => {
                    r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"CUR","size":9}],"folders":[]}}"#.to_string()
                }
                "/api/file/versions" => answer.clone(),
                _ => r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string(),
            })
            .await;
            let outcome = provider.list_versions("/f.txt").await;
            let message = format!("{outcome:?}");
            assert!(outcome.is_err() && message.contains(shown), "{message}");
            assert!(!message.contains("ECHO-SECRET"), "{message}");
        }
    }

    /// A folder listing that fails returns the status or the parse category
    /// and position only, and logs no more: the answer echoes the request
    /// with its API key, in the body or in a wrongly typed value serde would
    /// quote.
    #[test]
    fn a_failed_folder_listing_logs_and_returns_no_body() {
        // Alone in a child process: no other test's subscriber can
        // decide these callsites' interest first.
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::filelu::tests::a_failed_folder_listing_logs_and_returns_no_body",
        ) {
            return;
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
            #[derive(Clone, Default)]
            struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
            impl std::io::Write for Capture {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(buf);
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            impl<'writer> tracing_subscriber::fmt::MakeWriter<'writer> for Capture {
                type Writer = Capture;
                fn make_writer(&'writer self) -> Self::Writer {
                    self.clone()
                }
            }
            // A refusal, an API refusal whose `msg` holds the bare key, JSON
            // whose string `status` echoes the request, and JSON whose `size`
            // or `fld_id` does.
            for answer in [
                "!400 GET /api/folder/list?key=ECHO-SECRET-1",
                r#"{"status":403,"msg":"Wrong key ECHO-SECRET-1 for GET /api/folder/list"}"#,
                r#"{"status":"GET /api/folder/list?key=ECHO-SECRET-1","result":{}}"#,
                r#"{"status":200,"result":{"files":[{"name":"a","size":"GET /api/x?key=ECHO-SECRET-1"}],"folders":[]}}"#,
                r#"{"status":200,"result":{"files":[],"folders":[{"name":"b","fld_id":"GET /api/x?key=ECHO-SECRET-1"}]}}"#,
            ] {
                let (mut provider, _) = raw_provider_against(move |_, _, _| answer.to_string()).await;
                let capture = Capture::default();
                let subscriber = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::INFO)
                    .with_writer(capture.clone())
                    .finish();
                let _guard = crate::log_capture::set_default(subscriber);
                let outcome = provider.list("/").await;
                let logged = String::from_utf8_lossy(&capture.0.lock().unwrap()).to_string();
                let shown = format!("{outcome:?}");
                assert!(
                    matches!(&outcome, Err(e) if e.to_string().contains("not shown")),
                    "{shown}"
                );
                assert!(!logged.contains("ECHO-SECRET"), "{logged}");
                assert!(!shown.contains("ECHO-SECRET"), "{shown}");
            }
            });
    }

    /// An API error's `msg` is server text that can quote the request, a
    /// bare key with no `key=` in front of it: only its status and length
    /// reach the error.
    #[tokio::test]
    async fn an_api_error_message_is_not_shown() {
        let (mut provider, _) = provider_against(|_, _, _| {
            r#"{"status":403,"msg":"Wrong key ECHO-SECRET-3 for GET /api/folder/list"}"#.to_string()
        })
        .await;
        let outcome = provider.list("/").await;
        let shown = format!("{outcome:?}");
        assert!(
            matches!(&outcome, Err(ProviderError::ServerError(m)) if m.starts_with("API error 403")),
            "{shown}"
        );
        assert!(!shown.contains("ECHO-SECRET-3"), "{shown}");
    }

    /// FileLu promotes the version under its own code: a restore is done
    /// only when the file at the path is then that code, not another file of
    /// the same size uploaded in between.
    #[tokio::test]
    async fn a_restore_is_confirmed_by_the_code_of_the_version_promoted() {
        let restored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut provider, calls) = provider_against(move |_, path, query| {
            let done = restored.load(std::sync::atomic::Ordering::SeqCst);
            match path {
                LISTING if query.get("page").is_some_and(|p| p != "1") => {
                    r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string()
                }
                LISTING if done => {
                    r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"OTHER","size":9,"uploaded":"2026-11-01 11:40:00"}],"folders":[]}}"#.to_string()
                }
                LISTING => {
                    r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"CUR","size":9,"uploaded":"2026-11-01 11:32:01"}],"folders":[]}}"#.to_string()
                }
                "/api/file/versions" if query.get("file_code").map(String::as_str) == Some("CUR") => {
                    r#"{"status":200,"msg":"OK","result":{"versions":[{"code":"V1","size":9,"uploaded":"2026-11-01 11:31:51"}]}}"#.to_string()
                }
                "/api/file/versions" => {
                    r#"{"status":200,"msg":"OK","result":{"versions":[]}}"#.to_string()
                }
                "/api/file/version_restore" => {
                    restored.store(true, std::sync::atomic::Ordering::SeqCst);
                    r#"{"status":200,"msg":"OK"}"#.to_string()
                }
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        let outcome = provider.restore_version("/f.txt", "V1").await;
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("list its versions again")),
            "{outcome:?}"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("/api/file/version_restore")),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// Versions are listed after the file itself, newest first, each by its
    /// own code, with its upload time as a UTC instant.
    #[tokio::test]
    async fn versions_are_listed_newest_first_by_their_own_codes() {
        let (mut provider, _) = provider_with_versions(AfterDelete::Removes).await;
        assert!(provider.supports_versions());
        let versions = provider.list_versions("/d/f.txt").await.unwrap();
        let listed: Vec<(&str, Option<&str>, u64)> = versions
            .iter()
            .skip(1)
            .map(|v| (v.id.as_str(), v.modified.as_deref(), v.size))
            .collect();
        assert_eq!(versions[0].id, "CUR:current");
        assert_eq!(versions[0].size, 9);
        assert_eq!(
            listed,
            [
                ("V2", Some("2026-11-01T16:31:52Z"), 9),
                ("V1", Some("2026-11-01T16:31:51Z"), 9)
            ]
        );
    }

    /// Row 0 of the dialog, `current`, is the file itself: its download is
    /// the file's own (the live link, here answered 404 "gone", never a
    /// version code), and its restore and delete send no request at all.
    #[tokio::test]
    async fn the_current_row_is_the_file_itself_for_every_version_operation() {
        let current = super::super::CURRENT_VERSION_ID;
        let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        let outcome = provider
            .download_version("/d/f.txt", current, out.to_str().unwrap())
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::TransferFailed(ref m)) if m.contains("404") && m.contains("gone")),
            "{outcome:?}"
        );
        let seen = calls.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|c| c == "/api/file/direct_link?file_code=CUR"),
            "{seen:?}"
        );
        assert!(seen.iter().all(|c| !c.contains("versions")), "{seen:?}");

        // The listed current row is file CUR by its code; listed from
        // another file, it is refused before any link is asked for.
        let listed = provider.list_versions("/d/f.txt").await.unwrap();
        assert_eq!(listed[0].id, "CUR:current");
        let before = calls.lock().unwrap().len();
        let other = provider
            .download_version("/d/f.txt", "OTHER:current", out.to_str().unwrap())
            .await;
        assert!(
            matches!(&other, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{other:?}"
        );
        assert!(
            calls.lock().unwrap()[before..]
                .iter()
                .all(|c| !c.contains("direct_link")),
            "{:?}",
            calls.lock().unwrap()
        );

        let before = calls.lock().unwrap().len();
        for id in [current, "CUR:current"] {
            assert!(matches!(
                provider.restore_version("/d/f.txt", id).await,
                Err(ProviderError::NotSupported(_))
            ));
            assert!(matches!(
                provider.delete_version("/d/f.txt", id).await,
                Err(ProviderError::NotSupported(_))
            ));
        }
        let sent = calls.lock().unwrap().clone();
        assert_eq!(sent.len(), before, "{sent:?}");
    }

    /// A direct link answered with an error status fails the download, and
    /// the error page is not written as the file.
    #[tokio::test]
    async fn a_download_answered_with_an_http_error_fails_and_writes_nothing() {
        let (mut provider, _) = provider_with_versions(AfterDelete::Removes).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        let local = out.to_str().unwrap();

        let outcome = provider.download("/d/f.txt", local, None).await;
        assert!(
            matches!(outcome, Err(ProviderError::TransferFailed(ref m)) if m.contains("404") && m.contains("gone")),
            "{outcome:?}"
        );
        let outcome = provider.download_version("/d/f.txt", "V2", local).await;
        assert!(
            matches!(outcome, Err(ProviderError::TransferFailed(ref m)) if m.contains("403") && m.contains("denied")),
            "{outcome:?}"
        );
        assert!(!out.exists());

        let outcome = provider.download_to_bytes("/d/f.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::TransferFailed(ref m)) if m.contains("404") && m.contains("gone")),
            "{outcome:?}"
        );
    }

    /// A direct link answered with a success that is not the whole file
    /// (204 has no body, 206 only part) fails like an error.
    #[tokio::test]
    async fn a_download_answered_with_less_than_the_whole_file_fails() {
        for (status, body) in [("204", ""), ("206", "PIECE")] {
            let reply = format!("!{status} {body}");
            let (mut provider, _) = provider_against(move |origin, path, _| match path {
                LISTING => {
                    r#"{"status":200,"result":{"files":[{"name":"f.txt","file_code":"CUR"}],"folders":[]}}"#
                        .to_string()
                }
                "/api/file/direct_link" => {
                    format!(r#"{{"status":200,"result":{{"url":"{origin}/blob"}}}}"#)
                }
                "/blob" => reply.clone(),
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("f.txt");
            let outcome = provider
                .download("/f.txt", out.to_str().unwrap(), None)
                .await;
            assert!(
                matches!(outcome, Err(ProviderError::TransferFailed(ref m)) if m.contains(status) && !m.contains("PIECE")),
                "{status}: {outcome:?}"
            );
            assert!(!out.exists(), "{status}");
        }
    }

    /// A refreshed lookup that finds a folder gone drops what was cached
    /// below it.
    #[tokio::test]
    async fn a_lookup_that_finds_the_folder_gone_drops_its_cached_files() {
        let (mut provider, _) = provider_against(move |_, path, _| match path {
            LISTING => r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string(),
            _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
        })
        .await;
        let cached = CacheEntry {
            is_dir: false,
            fld_id: 7,
            fld_token: None,
            file_code: "OLD".to_string(),
            size: 9,
            modified: None,
            hash: None,
            read_at: Instant::now(),
        };
        provider
            .path_cache
            .insert("/d/f.txt".to_string(), cached.clone());
        provider.path_cache.insert("/dd/g.txt".to_string(), cached);
        let outcome = provider.list_versions("/d/f.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(ref p)) if p == "/d"),
            "{outcome:?}"
        );
        assert!(!provider.path_cache.contains_key("/d/f.txt"));
        assert!(provider.path_cache.contains_key("/dd/g.txt"));
    }

    /// A versions lookup whose listing fails leaves the file's cached entry
    /// in place for the next lookup.
    #[tokio::test]
    async fn a_failed_versions_lookup_keeps_the_cached_entry() {
        let (mut provider, _) = provider_against(move |_, path, query| {
            let root = query.get("folder_path").map(String::as_str) == Some("/");
            match path {
                LISTING if root => {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                }
                LISTING => "!403 denied".to_string(),
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        let cached = CacheEntry {
            is_dir: false,
            fld_id: 7,
            fld_token: None,
            file_code: "CUR".to_string(),
            size: 9,
            modified: None,
            hash: None,
            read_at: Instant::now(),
        };
        provider
            .path_cache
            .insert("/d/f.txt".to_string(), cached.clone());
        assert!(provider.list_versions("/d/f.txt").await.is_err());
        assert_eq!(
            provider
                .path_cache
                .get("/d/f.txt")
                .map(|e| e.file_code.as_str()),
            Some("CUR")
        );
    }

    /// Only files have versions: a folder is refused before FileLu is asked.
    #[tokio::test]
    async fn a_folder_has_no_versions_to_ask_for() {
        let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
        let outcome = provider.list_versions("/d").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(_))),
            "{outcome:?}"
        );
        let calls = calls.lock().unwrap();
        assert!(
            !calls.iter().any(|c| c.contains("file/versions")),
            "{calls:?}"
        );
    }

    /// A version is downloaded by its own code, and only a code listed as a
    /// version of that file is used.
    #[tokio::test]
    async fn a_version_is_downloaded_by_its_code_and_only_if_listed() {
        let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("v1.txt");
        provider
            .download_version("/d/f.txt", "V1", out.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "VERSION-1");
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "/api/file/direct_link?file_code=V1"),
            "{:?}",
            calls.lock().unwrap()
        );

        let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
        let outcome = provider
            .download_version("/d/f.txt", "OTHER", out.to_str().unwrap())
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| !c.contains("direct_link")),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// The restore names the current file and the version; the file's code
    /// changes, so its cache entry goes.
    #[tokio::test]
    async fn a_restore_names_the_current_file_and_the_version() {
        let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
        provider.restore_version("/d/f.txt", "V1").await.unwrap();
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "/api/file/version_restore?file_code=CUR&version_code=V1"),
            "{:?}",
            calls.lock().unwrap()
        );
        assert!(!provider.path_cache.contains_key("/d/f.txt"));

        let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
        let outcome = provider.restore_version("/d/f.txt", "CUR").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| !c.contains("version_restore")),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// A restore or delete that already committed can still answer 503.
    /// Sending it again would report failure for a change that finished.
    #[tokio::test]
    async fn a_version_change_that_returns_503_is_not_sent_again() {
        let (mut provider, calls) =
            provider_with_versions_answer(AfterDelete::Removes, Some(503)).await;
        let outcome = provider.restore_version("/d/f.txt", "V1").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref message)) if message.contains("may have completed")),
            "{outcome:?}"
        );
        {
            let recorded = calls.lock().unwrap();
            assert_eq!(
                recorded
                    .iter()
                    .filter(|call| call.contains("version_restore"))
                    .count(),
                1,
                "{recorded:?}"
            );
        }

        let (mut provider, calls) =
            provider_with_versions_answer(AfterDelete::Removes, Some(503)).await;
        let outcome = provider.delete_version("/d/f.txt", "V1").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref message)) if message.contains("may have completed")),
            "{outcome:?}"
        );
        let recorded = calls.lock().unwrap();
        assert_eq!(
            recorded
                .iter()
                .filter(|call| call.contains("version_delete"))
                .count(),
            1,
            "{recorded:?}"
        );
    }

    /// `version_delete` takes the code alone, so a code that is not one of
    /// this file's versions (the current file's own code among them) is never
    /// sent: it would delete something else.
    #[tokio::test]
    async fn only_a_listed_version_is_deleted_and_the_deletion_is_checked() {
        let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
        provider.delete_version("/d/f.txt", "V1").await.unwrap();
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "/api/file/version_delete?version_code=V1"),
            "{:?}",
            calls.lock().unwrap()
        );

        for code in ["CUR", "OTHER"] {
            let (mut provider, calls) = provider_with_versions(AfterDelete::Removes).await;
            let outcome = provider.delete_version("/d/f.txt", code).await;
            assert!(
                matches!(outcome, Err(ProviderError::NotFound(_))),
                "{outcome:?}"
            );
            assert!(
                calls
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|c| !c.contains("version_delete")),
                "{code}: {:?}",
                calls.lock().unwrap()
            );
        }

        let (mut provider, _) = provider_with_versions(AfterDelete::KeepsIt).await;
        let outcome = provider.delete_version("/d/f.txt", "V1").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("still lists it")),
            "{outcome:?}"
        );
    }

    /// A check that cannot show the version gone does not confirm the
    /// deletion, and the error says FileLu accepted it.
    #[tokio::test]
    async fn a_deletion_the_check_cannot_confirm_is_an_error_that_names_the_acceptance() {
        for (after, says) in [
            (AfterDelete::DropsTheKey, "lists no versions at all"),
            (AfterDelete::FailsToList, "the check that it is gone failed"),
        ] {
            let (mut provider, _) = provider_with_versions(after).await;
            let outcome = provider.delete_version("/d/f.txt", "V1").await;
            assert!(
                matches!(outcome, Err(ProviderError::ServerError(ref m))
                    if m.contains("accepted the deletion of version V1") && m.contains(says)),
                "{outcome:?}"
            );
        }
    }

    /// The versions are asked for under the file's current code, not one
    /// left in the cache from before a replace.
    #[tokio::test]
    async fn versions_are_asked_for_under_the_current_code() {
        let (mut provider, _) = provider_with_versions(AfterDelete::Removes).await;
        provider.path_cache.insert(
            "/d/f.txt".to_string(),
            CacheEntry {
                is_dir: false,
                fld_id: 7,
                fld_token: None,
                file_code: "STALE".to_string(),
                size: 9,
                modified: None,
                hash: None,
                read_at: Instant::now(),
            },
        );
        let versions = provider.list_versions("/d/f.txt").await.unwrap();
        // The file itself, then its two past versions.
        assert_eq!(versions.len(), 3, "{versions:?}");
    }

    /// A parent folder too large to list whole still finds the file it
    /// lists, and its versions with it.
    #[tokio::test]
    async fn a_file_in_a_folder_too_large_to_list_whole_has_its_versions() {
        let (mut provider, calls) = provider_against(move |_, path, query| {
            let root = query.get("folder_path").map(String::as_str) == Some("/");
            let page_one = query.get("page").is_none_or(|p| p == "1");
            match path {
                LISTING if root && page_one => {
                    r#"{"status":200,"result":{"files":[],"folders":[{"name":"d","fld_id":7}]}}"#
                        .to_string()
                }
                LISTING if root => {
                    r#"{"status":200,"result":{"files":[],"folders":[]}}"#.to_string()
                }
                LISTING => {
                    // A prefix: the total says there are more.
                    let page = query.get("page").cloned().unwrap_or_default();
                    let mut files: Vec<_> = (0..100)
                        .map(|i| serde_json::json!({"name": format!("p{page}-{i}"), "file_code": format!("C{page}-{i}")}))
                        .collect();
                    if page_one {
                        files[0] = serde_json::json!({"name": "f.txt", "file_code": "CUR"});
                    }
                    serde_json::json!({"status":200,"result":{"files":files,"folders":[],"total_files":20_000}}).to_string()
                }
                "/api/file/versions" => {
                    r#"{"status":200,"result":{"versions":[{"code":"V1","size":1,"uploaded":"2026-11-01 11:31:51"}]}}"#
                        .to_string()
                }
                _ => r#"{"status":200,"msg":"OK"}"#.to_string(),
            }
        })
        .await;
        let versions = provider.list_versions("/d/f.txt").await;
        assert!(
            // The file itself, then its one past version.
            matches!(versions, Ok(ref v) if v.len() == 2),
            "{versions:?}"
        );
        let calls = calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|c| c.contains("file/versions") && c.contains("file_code=CUR")),
            "{calls:?}"
        );
    }

    /// A Stop pressed while the copy still looks things up sends no write;
    /// without one the same copy is sent.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, _| {
            if request.contains("/file/clone") {
                fixture::reply(200, r#"{"status":200,"msg":"OK","result":{"filecode":"NEW"}}"#)
            } else if request.contains("/file/info") {
                fixture::reply(200, r#"{"status":200,"msg":"OK","result":[{"filecode":"SRC","size":"1"}]}"#)
            } else {
                fixture::reply(200, r#"{"status":200,"msg":"OK","result":{"files":[{"name":"a.txt","file_code":"SRC","fld_id":0}],"folders":[],"total_files":1}}"#)
            }
        })
        .await;
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(base);
        for (stop_on, copies) in [(None, 1), (Some("/list"), 0)] {
            seen.stop_on(stop_on);
            let copy = provider.server_side_copy("/a.txt", "/b.txt");
            let outcome = stoppable(seen.as_ref(), copy).await;
            assert_eq!(seen.count("/file/clone"), copies, "{outcome:?}");
            assert_eq!(outcome.is_ok(), copies == 1, "{outcome:?}");
            if copies == 0 {
                assert!(
                    matches!(outcome, Err(ProviderError::Cancelled)),
                    "{outcome:?}"
                );
            }
        }
    }

    /// Once the clone exists it gets its folder and its name, Stop or not,
    /// also when a step is refused at first.
    #[tokio::test]
    async fn a_stop_after_the_clone_still_places_it() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, nth| {
            if request.contains("/file/clone") {
                fixture::reply(200, r#"{"status":200,"msg":"OK","result":{"filecode":"NEW"}}"#)
            } else if request.contains("/file/set_folder") && nth == 1 {
                fixture::reply(429, "")
            } else if request.contains("/file/info") {
                fixture::reply(200, r#"{"status":200,"msg":"OK","result":[{"filecode":"SRC","size":"1"}]}"#)
            } else {
                fixture::reply(200, r#"{"status":200,"msg":"OK","result":{"files":[{"name":"a.txt","file_code":"SRC","fld_id":0}],"folders":[],"total_files":1}}"#)
            }
        })
        .await;
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(base);
        seen.stop_on(Some("/file/clone"));
        let copy = provider.server_side_copy("/a.txt", "/b.txt");
        stoppable(seen.as_ref(), copy).await.expect("a whole copy");
        assert_eq!(seen.count("/file/set_folder"), 2);
        assert_eq!(seen.count("/file/rename"), 1);
    }

    /// A file stored under another name is still removed after a Stop, also
    /// when the removal is refused at first, and the error says what happened
    /// instead of only that the copy was stopped.
    #[tokio::test]
    async fn a_stop_after_an_upload_still_settles_it() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let origin = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let server = std::sync::Arc::clone(&origin);
        let arrived = std::sync::atomic::AtomicBool::new(false);
        let (base, seen) = fixture::serve(move |request, nth| {
            use std::sync::atomic::Ordering;
            if request.contains("/upload/server") {
                let url = server.get().unwrap();
                let body = format!(r#"{{"status":200,"sess_id":"s","result":"{url}/up"}}"#);
                return fixture::reply(200, body);
            }
            if request.starts_with("POST /up") {
                arrived.store(true, Ordering::SeqCst);
                return fixture::reply(200, r#"[{"file_code":"NEW","file_status":"OK"}]"#);
            }
            if request.contains("/file/remove") {
                let status = if nth == 1 { 429 } else { 200 };
                return fixture::reply(status, r#"{"status":200,"msg":"OK"}"#);
            }
            let files = if arrived.load(Ordering::SeqCst) {
                r#"{"status":200,"result":{"files":[{"name":"g.txt","file_code":"NEW","fld_id":0}],"folders":[],"total_files":1}}"#
            } else {
                r#"{"status":200,"result":{"files":[],"folders":[],"total_files":0}}"#
            };
            fixture::reply(200, files)
        })
        .await;
        origin.set(base.clone()).unwrap();
        let mut provider = FileLuProvider::new(FileLuConfig {
            api_key: secrecy::SecretString::from("k".to_string()),
            initial_path: None,
        });
        provider.connected = true;
        provider.api_origin_override = Some(base);
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), b"x").unwrap();
        seen.stop_on(Some("/file/remove"));
        let upload = provider.upload(local.path().to_str().unwrap(), "/f.txt", None);
        let outcome = stoppable(seen.as_ref(), upload).await;
        assert!(
            matches!(&outcome, Err(ProviderError::InvalidPath(m)) if m.contains("moved to the FileLu trash")),
            "{outcome:?}"
        );
        assert_eq!(seen.count("/file/remove"), 2);
    }
}
