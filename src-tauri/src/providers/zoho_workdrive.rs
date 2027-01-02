//! Zoho WorkDrive Storage Provider
//!
//! Implements StorageProvider for Zoho WorkDrive using the WorkDrive API v1.
//! Uses OAuth2 for authentication. API follows JSON:API specification.
//!
//! Zoho WorkDrive hierarchy:
//!   Team → Workspaces → Team Folders → Files/Folders
//!
//! For personal use, we navigate the user's "privatespace" (My Folders).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde::{de, Deserialize, Deserializer};
use std::collections::HashMap;
use tracing::{debug, info};

use super::{
    http_retry::{send_with_retry_replayable, HttpRetryConfig},
    oauth2::{OAuth2Manager, OAuthConfig, OAuthProvider},
    sanitize_api_error, FileVersion, ProviderError, ProviderType, RemoteEntry,
    ShareLinkCapabilities, ShareLinkInfo, ShareLinkOptions, ShareLinkResult, StorageInfo,
    StorageProvider,
};

/// Test fixture for [`ZohoWorkdriveProvider::discover_team`]: when armed,
/// the discovery switches the active account to `active_user`, records the
/// account the OAuth manager was bound to (the just-switched active one
/// when unbound) and returns before any request.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct DiscoveryTestFixture {
    pub(crate) active_user: i64,
}

#[cfg(test)]
thread_local! {
    static DISCOVERY_TEST_FIXTURE: std::cell::Cell<Option<DiscoveryTestFixture>> =
        const { std::cell::Cell::new(None) };
    static DISCOVERY_TEST_LOG: std::cell::RefCell<Vec<i64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn discovery_test_fixture() -> Option<DiscoveryTestFixture> {
    DISCOVERY_TEST_FIXTURE.with(|c| c.get())
}

#[cfg(test)]
fn discovery_test_record(bound: i64) {
    DISCOVERY_TEST_LOG.with(|l| l.borrow_mut().push(bound));
}

/// Arm the `discover_team` fixture: the next discovery calls move the
/// active account to `active_user` and log the bound account of each. The
/// returned guard disarms the fixture on drop, so a panicking assert cannot
/// leave it armed for the next test on the same thread.
#[cfg(test)]
pub(crate) fn arm_discovery_test_fixture(active_user: i64) -> DiscoveryTestFixtureGuard {
    DISCOVERY_TEST_FIXTURE.with(|c| c.set(Some(DiscoveryTestFixture { active_user })));
    DISCOVERY_TEST_LOG.with(|l| l.borrow_mut().clear());
    DiscoveryTestFixtureGuard
}

#[cfg(test)]
pub(crate) struct DiscoveryTestFixtureGuard;

#[cfg(test)]
impl Drop for DiscoveryTestFixtureGuard {
    fn drop(&mut self) {
        DISCOVERY_TEST_FIXTURE.with(|c| c.set(None));
    }
}

/// The accounts the armed `discover_team` calls were bound to, in order.
#[cfg(test)]
pub(crate) fn discovery_test_log() -> Vec<i64> {
    DISCOVERY_TEST_LOG.with(|l| l.borrow().clone())
}

/// Zoho WorkDrive provider configuration
#[derive(Debug, Clone)]
pub struct ZohoWorkdriveConfig {
    pub client_id: String,
    pub client_secret: String,
    /// Zoho region: "us", "eu", "in", "au", "jp", "uk", "ca", "sa"
    pub region: String,
}

impl ZohoWorkdriveConfig {
    pub fn new(client_id: &str, client_secret: &str, region: &str) -> Self {
        Self {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
            region: region.to_string(),
        }
    }

    /// Zoho API domain for this region (different from web domain!)
    /// Web: workdrive.zoho.{tld}: API: www.zohoapis.{ext}
    fn api_domain(&self) -> &str {
        match self.region.as_str() {
            "eu" => "www.zohoapis.eu",
            "in" => "www.zohoapis.in",
            "au" => "www.zohoapis.com.au",
            "jp" => "www.zohoapis.jp",
            "uk" => "www.zohoapis.uk",
            "ca" => "www.zohoapis.ca",
            "sa" => "www.zohoapis.sa",
            "cn" => "www.zohoapis.com.cn",
            "ae" => "www.zohoapis.ae",
            _ => "www.zohoapis.com", // US default
        }
    }

    /// Download domain for this region (dedicated download servers).
    /// Different from API domain! API: www.zohoapis.{ext}: Download: download.zoho.{tld}
    fn download_domain(&self) -> &str {
        match self.region.as_str() {
            "eu" => "download.zoho.eu",
            "in" => "download.zoho.in",
            "au" => "download.zoho.com.au",
            "jp" => "download.zoho.jp",
            "cn" => "download.zoho.com.cn",
            "ae" => "files.zoho.ae",
            "ca" => "download.zohocloud.ca",
            "sa" => "files.zoho.sa",
            "uk" => "download.zoho.uk",
            _ => "download.zoho.com", // US default
        }
    }

    /// Upload server of the stream upload API for this region, as the Upload
    /// Large File API page lists them:
    /// https://www.zoho.com/workdrive/developer/docs/api/v1/upload-large-file-250mb.html
    /// The page lists no server for the UK data centre, so that region keeps
    /// the single-request upload (and its 250 MB limit) rather than a guessed
    /// host.
    fn upload_domain(&self) -> Option<&'static str> {
        match self.region.as_str() {
            "eu" => Some("upload.zoho.eu"),
            "in" => Some("upload.zoho.in"),
            "au" => Some("upload.zoho.com.au"),
            "jp" => Some("upload.zoho.jp"),
            "cn" => Some("upload.zoho.com.cn"),
            "ae" => Some("files.zoho.ae"),
            "ca" => Some("upload.zohocloud.ca"),
            "sa" => Some("files.zoho.sa"),
            "uk" => None,
            _ => Some("upload.zoho.com"), // US default, as api_domain
        }
    }

    /// API base URL for this region: www.zohoapis.{ext}/workdrive/api/v1
    /// Used for metadata operations (list, mkdir, delete, rename).
    pub fn api_base(&self) -> String {
        format!("https://{}/workdrive/api/v1", self.api_domain())
    }
}

// ── JSON:API response structures ──────────────────────────────────────────

/// JSON:API wrapper for a single resource
/// Which listing gave the team folders: WorkDrive's team folders, or its
/// workspaces read as team folders when that listing gives none.
/// A team folders listing offered and not read whole (see
/// [`ZohoWorkdriveProvider::fetch_team_folders`]).
#[derive(Debug)]
struct TeamFoldersUnread;

/// A listing read whole by [`ZohoWorkdriveProvider::fetch_team_folders`].
struct TeamFolderListing {
    source: TeamFolderSource,
    found: Vec<(String, String)>,
    /// The team folders listing was read whole in this read, with team
    /// folders or with none before the workspaces were read.
    team_folders_whole: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeamFolderSource {
    TeamFolders,
    Workspaces,
}

#[derive(Debug, Deserialize)]
struct JsonApiResponse<T> {
    data: T,
}

/// JSON:API wrapper for a list of resources
#[derive(Debug, Deserialize)]
struct JsonApiListResponse<T> {
    data: Vec<T>,
}

/// The team folders asked per page of `/teams/{id}/teamfolders`.
const TEAM_FOLDER_PAGE_LIMIT: usize = 50;
/// The pages of team folders read before the listing is given up.
const TEAM_FOLDER_MAX_PAGES: usize = 200;

/// A team folders or workspaces answer that says the listing is not offered
/// to this account (absent, not allowed for it, not implemented): only such
/// an answer lets discovery fall back or end with no team folders. A rate
/// limit, a token refused, a server error is no answer.
fn team_listing_not_offered(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::FORBIDDEN
            | reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::METHOD_NOT_ALLOWED
            | reqwest::StatusCode::GONE
            | reqwest::StatusCode::NOT_IMPLEMENTED
    )
}

/// One page of a folder listing, with the cursor to the next page.
#[derive(Debug, Deserialize)]
struct FolderPage {
    data: Vec<FileResource>,
    #[serde(default)]
    links: Option<PageLinks>,
}

#[derive(Debug, Deserialize)]
struct PageLinks {
    #[serde(default)]
    cursor: Option<PageCursor>,
}

/// `next` is the URL of the next page; its `page[next]` is the cursor.
#[derive(Debug, Deserialize)]
struct PageCursor {
    /// Absent is not "no": a next page named without it is refused.
    #[serde(default)]
    has_next: Option<bool>,
    #[serde(default)]
    next: Option<String>,
}

/// One page of a file's versions, with the cursor to the next page.
#[derive(Debug, Deserialize)]
struct VersionsPage {
    data: Vec<VersionResource>,
    #[serde(default)]
    links: Option<PageLinks>,
}

/// Team resource
#[derive(Debug, Deserialize)]
struct TeamResource {
    id: String,
    attributes: TeamAttributes,
}

#[derive(Debug, Deserialize)]
struct TeamAttributes {
    name: String,
    #[serde(
        default,
        alias = "used_storage",
        alias = "storage_used_in_bytes",
        alias = "used_storage_in_bytes",
        deserialize_with = "deserialize_optional_byte_amount"
    )]
    storage_used: Option<u64>,
    #[serde(
        default,
        alias = "storage_limit",
        alias = "storage_total",
        alias = "storage_quota_in_bytes",
        alias = "quota_in_bytes",
        deserialize_with = "deserialize_optional_byte_amount"
    )]
    storage_quota: Option<u64>,
}

fn deserialize_optional_byte_amount<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| v as u64)
            })
            .ok_or_else(|| de::Error::custom("invalid byte amount number"))
            .map(Some),
        Some(serde_json::Value::String(s)) => {
            parse_byte_amount(&s).map(Some).map_err(de::Error::custom)
        }
        Some(other) => Err(de::Error::custom(format!("invalid byte amount: {}", other))),
    }
}

fn parse_byte_amount(raw: &str) -> Result<u64, String> {
    let cleaned = raw.trim().replace(',', "");
    if cleaned.is_empty() {
        return Ok(0);
    }
    let (number_part, unit_part) = if cleaned.contains(char::is_whitespace) {
        let mut parts = cleaned.split_whitespace();
        (
            parts
                .next()
                .ok_or_else(|| "empty byte amount".to_string())?,
            parts.next().unwrap_or("bytes"),
        )
    } else {
        let split_at = cleaned
            .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
            .unwrap_or(cleaned.len());
        let (number, unit) = cleaned.split_at(split_at);
        (number, if unit.is_empty() { "bytes" } else { unit })
    };
    let number = number_part
        .parse::<f64>()
        .map_err(|e| format!("invalid byte amount '{}': {}", raw, e))?;
    if !number.is_finite() || number < 0.0 {
        return Err(format!("invalid byte amount '{}'", raw));
    }
    let unit = unit_part.to_ascii_lowercase();
    let multiplier = match unit.as_str() {
        "b" | "byte" | "bytes" => 1_f64,
        "kb" | "kib" => 1024_f64,
        "mb" | "mib" => 1024_f64.powi(2),
        "gb" | "gib" => 1024_f64.powi(3),
        "tb" | "tib" => 1024_f64.powi(4),
        "pb" | "pib" => 1024_f64.powi(5),
        _ => return Err(format!("unknown byte unit '{}'", unit)),
    };
    Ok((number * multiplier).round() as u64)
}

/// Largest file the single-request `POST /upload` accepts: "This API will
/// only upload files of size up to 250MB", and it answers 413 above that.
/// Read as decimal megabytes, the smaller reading, so a file either reading
/// would refuse takes the stream upload instead.
/// https://www.zoho.com/workdrive/developer/docs/api/v1/upload-file.html
const ZOHO_SINGLE_UPLOAD_MAX_BYTES: u64 = 250 * 1000 * 1000;

/// The upload server to use for a file of `size`, or `None` for the
/// single-request upload: at or below its documented limit, or in a region
/// whose upload server is not documented.
fn large_upload_host(config: &ZohoWorkdriveConfig, size: u64) -> Option<&'static str> {
    if size <= ZOHO_SINGLE_UPLOAD_MAX_BYTES {
        return None;
    }
    config.upload_domain()
}

/// A folder Zoho says is not there is that folder's failure. Anything else, a 403
/// included, may speak of the whole session, and stays a failure a search stops on.
fn list_folder_failure(status: reqwest::StatusCode, folder_id: &str, body: &str) -> ProviderError {
    let message = format!(
        "List files error {} (folder_id={}): {}",
        status,
        folder_id,
        sanitize_api_error(body)
    );
    if status == reqwest::StatusCode::NOT_FOUND {
        ProviderError::NotFound(message)
    } else {
        ProviderError::Other(message)
    }
}

/// A WorkDrive answer whose body broke off before it was read. Read as empty
/// text it failed later as `EOF while parsing a value at line 1 column 0`.
fn body_broke_off(what: &str, error: reqwest::Error) -> ProviderError {
    ProviderError::NetworkError(format!(
        "{what}: the answer broke off before its body was read: {}",
        error.without_url()
    ))
}

/// The name an upload sends, in the single-request upload's `filename` field
/// and in the stream upload's `x-filename`: URL-encoded, since WorkDrive
/// decodes both.
fn upload_filename_field(file_name: &str) -> String {
    urlencoding::encode(file_name).into_owned()
}

/// Entries asked for per listing request, as rclone asks. At 50 a folder of
/// 1000 entries took 20 requests, and the 20th listing of one folder within
/// a minute is refused (see [`FolderListings`]).
const LIST_PAGE_LIMIT: usize = 1000;

/// The cursor of the page after one of `count` entries, or `None` after the
/// last. The answer's cursor decides, an empty page included. Without a
/// cursor in the answer a short page is the last, as it was with offset
/// paging; a full one is an error, since the entries after it could not be
/// asked for and a listing without them reads them as deleted. A cursor
/// that names a next page without `has_next` says neither: an error, never
/// the end (every caller, the folder, workspace and version listings).
fn next_page_cursor(links: Option<&PageLinks>, count: usize) -> Result<Option<String>, String> {
    let cursor = links
        .and_then(|links| links.cursor.as_ref())
        .filter(|cursor| cursor.has_next.is_some() || cursor.next.is_some());
    match cursor {
        Some(cursor) if cursor.has_next.is_none() => {
            Err("the answer points to more entries without saying whether they follow".to_string())
        }
        Some(cursor) if cursor.has_next == Some(true) => cursor
            .next
            .as_deref()
            .and_then(|next| reqwest::Url::parse(next).ok())
            .and_then(|next| {
                next.query_pairs()
                    .find(|(key, _)| key == "page[next]")
                    .map(|(_, value)| value.into_owned())
            })
            .filter(|cursor| !cursor.is_empty())
            .map(Some)
            .ok_or_else(|| {
                "more entries follow, but the answer names no cursor to them".to_string()
            }),
        Some(_) => Ok(None),
        None if count < LIST_PAGE_LIMIT => Ok(None),
        None => Err(format!(
            "a page of {count} entries came without a cursor to the rest"
        )),
    }
}

/// The steady rate of WorkDrive API calls, rclone's default for Zoho: its
/// comments say a faster pace drains the account's allowance and brings
/// 429 answers with a Retry-After near 119 s. Not measured here.
const ZOHO_CALLS_PER_SECOND: f64 = 6.0;

/// Listings of one folder WorkDrive accepts within [`FOLDER_LISTING_WINDOW`].
/// Measured 2026-11-01: a folder listed 20 times in 4.2 s answered the 20th
/// with `429 F7008`, and refused its listings for the next 600 to 615 s,
/// its Retry-After counting down to 0. rclone measured the same 19, in a
/// rolling window of about 60 s.
const FOLDER_LISTINGS_PER_WINDOW: usize = 19;

/// rclone's 60 s window, plus a second for the clocks of both ends.
const FOLDER_LISTING_WINDOW: std::time::Duration = std::time::Duration::from_secs(61);

/// What a Retry-After asks, plus a second (rclone's margin): a listing sent
/// when the Retry-After had reached 0 was refused again (measured 2026-11-01).
const RETRY_AFTER_MARGIN: std::time::Duration = std::time::Duration::from_secs(1);

/// The wait after a 429 without Retry-After: rclone's, a minute and a second.
const RATE_LIMIT_FALLBACK: std::time::Duration = std::time::Duration::from_secs(61);

/// The longest Retry-After honoured. A refused listing measured waits about
/// 600 s; the shared parser stops at 300 s, and the retry it timed was
/// refused again with 299 s left.
const RETRY_AFTER_CAP: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// How long WorkDrive asks a refused request to wait: whole seconds, as it
/// sends them, or an HTTP date read by the shared parser.
fn zoho_retry_after(response: &reqwest::Response) -> Option<std::time::Duration> {
    let value = response.headers().get(reqwest::header::RETRY_AFTER)?;
    match value.to_str().ok()?.trim().parse::<u64>() {
        Ok(secs) => Some(std::time::Duration::from_secs(secs).min(RETRY_AFTER_CAP)),
        Err(_) => super::http_retry::parse_retry_after(response),
    }
}

/// The wait before sending again what WorkDrive answered with `status`: a 429
/// waits what Retry-After asks plus a margin, or [`RATE_LIMIT_FALLBACK`]; a
/// 5xx waits the shared backoff, or Retry-After when there is one.
fn zoho_retry_wait(
    status: reqwest::StatusCode,
    retry_after: Option<std::time::Duration>,
    attempt: u32,
    config: &HttpRetryConfig,
) -> std::time::Duration {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        retry_after.map_or(RATE_LIMIT_FALLBACK, |asked| asked + RETRY_AFTER_MARGIN)
    } else {
        retry_after.unwrap_or_else(|| super::http_retry::calculate_delay(attempt, config))
    }
}

/// A 5xx, which WorkDrive can answer after it carried the request out. A
/// 429 comes before.
fn is_server_failure(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 500 | 502 | 503 | 504)
}

/// Which answers [`ZohoWorkdriveProvider::send_api`] sends a request again on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resend {
    /// A 429 or a 5xx: sent twice, the request leaves what it leaves once.
    RefusedOrFailed,
    /// A 429 only. A request that creates something is not sent again after
    /// a 5xx without looking first, or it can create it twice.
    RefusedOnly,
}

/// The recent listings of each folder, so that a folder is listed at most
/// `limit` times in any `window`: a listing past that waits until the
/// oldest of them leaves the window. Every page is one listing, since it is
/// one request to the folder.
struct FolderListings {
    limit: usize,
    window: std::time::Duration,
    recent: std::sync::Mutex<HashMap<String, std::collections::VecDeque<tokio::time::Instant>>>,
}

impl FolderListings {
    fn new(limit: usize, window: std::time::Duration) -> Self {
        Self {
            limit,
            window,
            recent: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Take a turn to list `folder` at `now`, or say how long to wait for one.
    fn reserve(&self, folder: &str, now: tokio::time::Instant) -> Option<std::time::Duration> {
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let window = self.window;
        // Folders listed long ago are dropped once many are remembered.
        if recent.len() > 4096 {
            recent.retain(|_, stamps| stamps.back().is_some_and(|last| now < *last + window));
        }
        let stamps = recent.entry(folder.to_string()).or_default();
        while stamps.front().is_some_and(|first| *first + window <= now) {
            stamps.pop_front();
        }
        match stamps.front() {
            Some(first) if stamps.len() >= self.limit => Some(*first + window - now),
            _ => {
                stamps.push_back(now);
                None
            }
        }
    }
}

/// The pace of the WorkDrive requests of this process, one for all its
/// connections: WorkDrive counts the calls of an account and the listings
/// of a folder, not those of a connection. Two accounts used at once share
/// it, the cautious side.
struct ZohoPace {
    calls: super::tpslimit::TpsLimiter,
    listings: FolderListings,
}

impl ZohoPace {
    fn new() -> Self {
        Self {
            calls: super::tpslimit::TpsLimiter::new(ZOHO_CALLS_PER_SECOND, 1.0),
            listings: FolderListings::new(FOLDER_LISTINGS_PER_WINDOW, FOLDER_LISTING_WINDOW),
        }
    }

    fn shared() -> std::sync::Arc<Self> {
        static SHARED: std::sync::OnceLock<std::sync::Arc<ZohoPace>> = std::sync::OnceLock::new();
        SHARED
            .get_or_init(|| std::sync::Arc::new(ZohoPace::new()))
            .clone()
    }
}

/// Whether a stream upload response reports `file_name` as stored. The API
/// answers with the files it stored, `{"data":[{"attributes":{"file_name":
/// ...}}]}` (observed live on 2026-09-24), and leaves failed ones out, so an
/// absent name is a failure even under a success status.
fn stream_upload_stored(response: &str, file_name: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(response)
        .ok()
        .and_then(|v| v.get("data").and_then(|d| d.as_array()).cloned())
        .map(|entries| {
            entries.iter().any(|e| {
                e.pointer("/attributes/file_name").and_then(|n| n.as_str()) == Some(file_name)
            })
        })
        .unwrap_or(false)
}

/// The first `max` bytes of a response for a log line, cut on a character
/// boundary: slicing at a raw byte index panics when a multibyte character
/// (a file name in a Zoho response, for one) straddles it, and that panic
/// would fail an upload that had already been stored.
fn log_preview(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// Error reported when neither a team nor a personal privatespace can be found.
/// Personal accounts have no team, so "create a team" is never the only answer:
/// an empty result almost always means the wrong region or WorkDrive not enabled.
const NO_TEAM_NO_PRIVATESPACE_ERROR: &str = "No WorkDrive team and no personal My Folders (privatespace) found for this account. Check that the configured region matches your Zoho account (eu, com, in, com.au, jp, uk, ca, sa) and that WorkDrive is enabled for it. Personal accounts connect through the privatespace of their own user id, so an empty result is usually a region mismatch.";

const ZOHO_USED_QUOTA_KEYS: &[&str] = &[
    "storage_used",
    "used_storage",
    "storageUsed",
    "usedStorage",
    "storage_used_in_bytes",
    "used_storage_in_bytes",
    "storageUsedInBytes",
    "usedStorageInBytes",
    "used_space",
    "usedSpace",
    "space_used",
    "spaceUsed",
    "consumed_storage",
    "consumedStorage",
];

const ZOHO_TOTAL_QUOTA_KEYS: &[&str] = &[
    "storage_quota",
    "storage_limit",
    "storage_total",
    "storageQuota",
    "storageLimit",
    "storageTotal",
    "storage_quota_in_bytes",
    "quota_in_bytes",
    "storageQuotaInBytes",
    "quotaInBytes",
    "total_storage",
    "totalStorage",
    "total_space",
    "totalSpace",
    "space_total",
    "spaceTotal",
    "allocated_storage",
    "allocatedStorage",
    "quota",
];

fn parse_byte_amount_value(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(n) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64)
        }),
        serde_json::Value::String(s) => parse_byte_amount(s).ok(),
        serde_json::Value::Object(map) => map
            .get("bytes")
            .or_else(|| map.get("value"))
            .and_then(parse_byte_amount_value),
        _ => None,
    }
}

fn find_byte_amount_by_keys(value: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    match value {
        serde_json::Value::Object(map) => {
            for key in keys {
                if let Some(parsed) = map.get(*key).and_then(parse_byte_amount_value) {
                    return Some(parsed);
                }
            }
            map.values()
                .find_map(|nested| find_byte_amount_by_keys(nested, keys))
        }
        serde_json::Value::Array(items) => items
            .iter()
            .find_map(|nested| find_byte_amount_by_keys(nested, keys)),
        _ => None,
    }
}

/// Team current user info (for getting teamUserID)
#[derive(Debug, Deserialize)]
struct TeamCurrentUserResource {
    id: String,
}

/// Privatespace / workspace info
#[derive(Debug, Deserialize)]
struct WorkspaceResource {
    id: String,
}

/// Extract the privatespace (My Folders) root id from a
/// `GET /users/{id}/privatespace` body. Zoho answers either with a JSON:API
/// list (`{"data": [...]}`) or with a single object (`{"data": {...}}`),
/// depending on account type, so both shapes are accepted.
/// The private space a successful lookup names. `Ok(None)` only for an
/// answer that lists none (`"data": []`): a body that is no such answer (cut
/// short, empty, an error document) is `Err`, never an absent private space,
/// which would connect with the team id as the root.
fn parse_privatespace_id(body: &str) -> Result<Option<String>, ()> {
    if let Ok(list) = serde_json::from_str::<JsonApiListResponse<WorkspaceResource>>(body) {
        return Ok(list.data.into_iter().next().map(|first| first.id));
    }
    serde_json::from_str::<JsonApiResponse<WorkspaceResource>>(body)
        .map(|single| Some(single.data.id))
        .map_err(|_| ())
}

/// Workspace list resource (for GET /teams/{id}/workspaces)
/// One page of `/teams/{id}/workspaces`, with the cursor to the next page.
#[derive(Debug, Deserialize)]
struct WorkspacePage {
    data: Vec<WorkspaceListResource>,
    #[serde(default)]
    links: Option<PageLinks>,
}

#[derive(Debug, Deserialize)]
struct WorkspaceListResource {
    id: String,
    #[allow(dead_code)]
    attributes: WorkspaceListAttributes,
}

#[derive(Debug, Deserialize)]
struct WorkspaceListAttributes {
    #[allow(dead_code)]
    name: String,
}

/// Team Folder resource (inside a workspace)
#[derive(Debug, Deserialize)]
struct TeamFolderResource {
    id: String,
    attributes: TeamFolderAttributes,
}

#[derive(Debug, Deserialize)]
struct TeamFolderAttributes {
    name: String,
    #[serde(default)]
    #[allow(dead_code)]
    modified_time: Option<String>,
}

/// File/Folder resource from WorkDrive API
#[derive(Debug, Deserialize)]
struct FileResource {
    id: String,
    attributes: FileAttributes,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct FileAttributes {
    #[serde(rename = "name")]
    name: String,
    /// "file" or "folder" (Zoho may use either "type" or "is_folder")
    #[serde(rename = "type", default)]
    file_type: String,
    /// Fallback: boolean is_folder field
    #[serde(default)]
    is_folder: Option<bool>,
    #[serde(rename = "storage_info", default)]
    storage_info: Option<StorageInfoAttr>,
    #[serde(rename = "modified_time", default)]
    modified_time: Option<String>,
    #[serde(rename = "modified_time_i18", default)]
    modified_time_i18: Option<String>,
    /// File extension (e.g. "pdf", "docx")
    #[serde(default)]
    extn: Option<String>,
    /// Direct download URL provided by Zoho (e.g. "https://download-accl.zoho.com/v1/workdrive/download/{id}")
    #[serde(default)]
    download_url: Option<String>,
    /// Labels applied to this file (returned by file list/detail APIs)
    #[serde(default)]
    labels: Option<Vec<serde_json::Value>>,
}

impl FileResource {
    /// A discovered team folder lives at the virtual root, not inside the
    /// account's team ID or a same-named private-space child. The caller
    /// verifies access to its discovered ID before returning this entry.
    fn discovered_folder(id: String, name: &str) -> Self {
        Self {
            id,
            attributes: FileAttributes {
                name: name.to_string(),
                file_type: "folder".into(),
                is_folder: Some(true),
                storage_info: None,
                modified_time: None,
                modified_time_i18: None,
                extn: None,
                download_url: None,
                labels: None,
            },
        }
    }
    fn is_folder(&self) -> bool {
        self.attributes.file_type == "folder" || self.attributes.is_folder.unwrap_or(false)
    }
}

#[derive(Debug, Deserialize)]
struct StorageInfoAttr {
    /// Human-readable size string (e.g. "6.35 KB"): not used for parsing
    #[serde(default)]
    #[allow(dead_code)]
    size: Option<String>,
    /// Numeric size in bytes
    #[serde(default)]
    size_in_bytes: Option<u64>,
}

/// User info from /users/me
#[derive(Debug, Deserialize)]
struct UserResource {
    #[allow(dead_code)]
    id: String,
    attributes: UserAttributes,
}

#[derive(Debug, Deserialize)]
struct UserAttributes {
    email_id: Option<String>,
    /// WorkDrive role (e.g. "admin", "organizer")
    #[serde(default)]
    #[allow(dead_code)]
    role: Option<String>,
    /// Account edition (e.g. "PERSONAL", "TEAM"): logged for diagnostics only,
    /// discovery never gates on it because some accounts omit the field.
    #[serde(default)]
    edition: Option<String>,
}

// ── Share link response structures ────────────────────────────────────────

/// Share link resource from WorkDrive Links API
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct ZohoShareLink {
    pub id: String,
    pub attributes: ZohoShareLinkAttributes,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct ZohoShareLinkAttributes {
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub link_name: Option<String>,
    #[serde(default)]
    pub link_type: Option<String>,
    #[serde(default)]
    pub allow_download: Option<bool>,
    #[serde(default)]
    pub request_user_data: Option<bool>,
    #[serde(default)]
    pub expiry_date: Option<String>,
    #[serde(default)]
    pub is_password_protected: Option<bool>,
    #[serde(default)]
    pub created_time: Option<String>,
    #[serde(default)]
    pub resource_id: Option<String>,
}

// ── Version response structures ───────────────────────────────────────────

/// Version resource from WorkDrive API
#[derive(Debug, Deserialize)]
struct VersionResource {
    attributes: VersionAttributes,
}

/// A version as the WorkDrive API answers it (documented, and measured live
/// 2026-11-16): `version_number` (`2.0`, a string in older answers) is what
/// a download (`?version=`) and a restore (`revert_to`) take; the resource
/// `id` is neither.
#[derive(Debug, Deserialize)]
struct VersionAttributes {
    /// Epoch milliseconds of the upload that made this version.
    #[serde(default)]
    created_time_in_milliseconds: Option<serde_json::Value>,
    /// Bytes: the size of this version in the live answer.
    #[serde(default)]
    file_size: Option<serde_json::Value>,
    /// Named in the documented sample, `0` in the live answer of 2026-11-16:
    /// read only when `file_size` is missing.
    #[serde(default)]
    size_in_bytes: Option<serde_json::Value>,
    /// Display name of who uploaded this version.
    #[serde(default)]
    created_by: Option<serde_json::Value>,
    /// Kept as written (`1.10` stays `1.10`): parsed as a JSON number it
    /// would read `1.1`, another version's number and place.
    #[serde(default)]
    version_number: Option<Box<serde_json::value::RawValue>>,
}

/// A JSON number, or a number written as a string.
fn json_number(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// The version number as WorkDrive writes it in `revert_to` (`"5.0"`): the
/// text of the answer, string or number, never re-printed from a float; a
/// whole number keeps its `.0`.
fn version_label(raw: &serde_json::value::RawValue) -> Option<String> {
    let text = raw.get().trim();
    let text = if text.starts_with('"') {
        serde_json::from_str::<String>(text).ok()?
    } else if text.parse::<f64>().is_ok() {
        text.to_string()
    } else {
        return None;
    };
    let text = text.trim();
    // Dotted whole numbers only (`2.0`, `1.10`): `1e3` or `-1` would be sent
    // as a `revert_to` no version has.
    if text.contains('.') {
        version_parts(text).map(|_| text.to_string())
    } else if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("{text}.0"))
    } else {
        None
    }
}

/// The version number a restore answer names as made (`data.attributes`,
/// one resource or the first of a list), as [`version_label`] reads it.
fn zoho_made_version(body: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct One {
        data: VersionResource,
    }
    #[derive(Deserialize)]
    struct Many {
        data: Vec<VersionResource>,
    }
    let resource = match serde_json::from_str::<One>(body) {
        Ok(one) => one.data,
        Err(_) => serde_json::from_str::<Many>(body)
            .ok()?
            .data
            .into_iter()
            .next()?,
    };
    version_label(resource.attributes.version_number.as_deref()?)
}

/// A version number compared part by part (`1.10` after `1.9`, `2` equal to
/// `2.0`); `None` for a label that is not dotted whole numbers.
fn version_parts(label: &str) -> Option<Vec<u64>> {
    let mut parts = label
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// A versions answer in the order every `list_versions` answers in
/// ([`super::versions_current_first`]). Zoho lists the current version too,
/// as the highest `version_number`, and promises no order: the highest
/// number first, then the others by number, newest first. A row's id is its
/// version number bound to the file it was listed from
/// ([`super::bind_version_to_file`]): download and restore take the number,
/// and only from that file. A row without a number has nothing either takes
/// (the resource id is not a version number): the listing is refused.
fn versions_in_dialog_order(
    file_id: &str,
    mut data: Vec<VersionResource>,
) -> Result<Vec<FileVersion>, ProviderError> {
    if data.iter().any(|v| {
        v.attributes
            .version_number
            .as_deref()
            .and_then(version_label)
            .is_none()
    }) {
        return Err(ProviderError::ParseError(
            "WorkDrive listed a version without its version number: it cannot be \
             downloaded or restored"
                .into(),
        ));
    }
    let number = |v: &VersionResource| {
        v.attributes
            .version_number
            .as_deref()
            .and_then(version_label)
            .and_then(|label| version_parts(&label))
    };
    let millis = |v: &VersionResource| {
        v.attributes
            .created_time_in_milliseconds
            .as_ref()
            .and_then(json_number)
            .unwrap_or(0.0)
    };
    data.sort_by(|a, b| {
        number(b)
            .cmp(&number(a))
            .then(millis(b).total_cmp(&millis(a)))
    });
    Ok(data
        .into_iter()
        .map(|v| {
            let attributes = v.attributes;
            let modified = attributes
                .created_time_in_milliseconds
                .as_ref()
                .and_then(json_number)
                .and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64))
                .map(|at| at.format("%Y-%m-%d %H:%M:%SZ").to_string());
            // `file_size` is bytes; the fallback `size_in_bytes` can carry
            // its unit (`"90.0 KB"` in Zoho's sample).
            let size = match attributes.file_size.as_ref() {
                Some(bytes) => json_number(bytes).map(|bytes| bytes as u64),
                None => attributes
                    .size_in_bytes
                    .as_ref()
                    .and_then(parse_byte_amount_value),
            }
            .unwrap_or(0);
            let modified_by = match attributes.created_by {
                Some(serde_json::Value::String(name)) if !name.trim().is_empty() => Some(name),
                _ => None,
            };
            FileVersion {
                id: super::bind_version_to_file(
                    file_id,
                    &attributes
                        .version_number
                        .as_deref()
                        .and_then(version_label)
                        .unwrap_or_default(),
                ),
                modified,
                size,
                modified_by,
                deleted: false,
            }
        })
        .collect())
}

/// The documented restore body: `revert_to` is the version number, the file
/// is named by `resource_id`.
fn restore_version_body(file_id: &str, version: &str) -> String {
    serde_json::json!({
        "data": {
            "attributes": { "revert_to": version, "resource_id": file_id },
            "type": "versions",
        }
    })
    .to_string()
}

// ── Zoho native document export map ───────────────────────────────────────

/// Zoho native doc type → (Writer/Sheet/Show API path, export format, Office extension)
/// When downloading native docs, we use the Zoho Writer/Sheet/Show API for conversion.
const ZOHO_NATIVE_EXPORT_MAP: &[(&str, &str, &str, &str)] = &[
    // (extension/file_type, API product path, export format, Office extension)
    ("zw", "writer", "docx", ".docx"),
    ("zohowriter", "writer", "docx", ".docx"),
    ("writer", "writer", "docx", ".docx"),
    ("zs", "sheet", "xlsx", ".xlsx"),
    ("zohosheet", "sheet", "xlsx", ".xlsx"),
    ("spreadsheet", "sheet", "xlsx", ".xlsx"),
    ("zp", "show", "pptx", ".pptx"),
    ("zohoshow", "show", "pptx", ".pptx"),
    ("presentation", "show", "pptx", ".pptx"),
];

/// Body of a relocation (`PATCH {api_base}/files`).
///
/// WorkDrive has no per-file `/files/{id}/move` route: that URL is rejected by
/// the API gateway itself with `F6016 — URL Rule is not configured` (#451).
/// Relocating is a bulk metadata write on the *collection* endpoint, so `data`
/// is an array and each element carries its own item id.
fn move_request_body(file_id: &str, parent_id: &str) -> serde_json::Value {
    serde_json::json!({
        "data": [{
            "attributes": { "parent_id": parent_id },
            "id": file_id,
            "type": "files"
        }]
    })
}

/// Check if file extension is a Zoho native document, return export info
fn zoho_native_export_info(extn: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let lower = extn.to_lowercase();
    ZOHO_NATIVE_EXPORT_MAP
        .iter()
        .find(|(ext, _, _, _)| *ext == lower)
        .map(|(_, product, format, office_ext)| (*product, *format, *office_ext))
}

// ── Provider implementation ───────────────────────────────────────────────

/// A resolution may already have fetched its target. This listing lives only
/// for the current operation; alias provenance is separate from cache presence.
struct FolderResolution {
    id: String,
    listing: Option<Vec<FileResource>>,
    alias_derived: bool,
}

/// What a connection learned that the next connect of the same account to
/// the same team takes back: the team folders trashed since, and whether the
/// team had team folders. Kept apart from the connection, so an operation
/// never acts on it, and kept across connects that fail.
#[derive(Debug)]
struct RetiredConnection {
    account_id: String,
    team_id: String,
    trashed_team_folders: Vec<(String, String)>,
    had_team_folders: bool,
}

/// Zoho WorkDrive Storage Provider
pub struct ZohoWorkdriveProvider {
    config: ZohoWorkdriveConfig,
    oauth_manager: OAuth2Manager,
    client: reqwest::Client,
    connected: bool,
    /// Current folder ID (starts with privatespace root)
    current_folder_id: String,
    /// Human-readable current path
    current_path: String,
    /// Only legacy alias cwd must follow later real-name precedence. Ordinary
    /// cwd remains bound to its ID even when a cache entry is invalidated.
    current_is_legacy_alias: bool,
    /// Cache: path → folder_id
    folder_cache: HashMap<String, String>,
    /// Team ID (discovered on connect)
    team_id: Option<String>,
    /// Privatespace (workspace) ID: needs different list endpoint than folder IDs
    privatespace_id: Option<String>,
    /// Authenticated user email
    account_email: Option<String>,
    /// Authenticated user id (`/users/me`): who the connection is, where the
    /// email is optional
    account_id: Option<String>,
    /// Team-specific user ID (for labels API)
    team_user_id: Option<String>,
    /// Team folders discovered during connect: (id, name)
    team_folders: Vec<(String, String)>,
    /// The listing [`Self::team_folders`] was read from.
    team_folders_source: Option<TeamFolderSource>,
    /// The team folders' listing was offered and could not be read whole,
    /// with no mapping kept from before: a root name is then not known to
    /// be private.
    team_folders_unread: bool,
    /// The same account and team had team folders in the connection before:
    /// an empty workspaces listing read in place of a team folders listing
    /// not offered does not make it an empty team.
    team_folders_known_before: bool,
    /// The team folders listing answered (a page offered, its body read or
    /// not) since a listing was last accepted: set before each page's body is
    /// read, so a listing that broke off or was dropped half way leaves it,
    /// and cleared only when a listing read whole is kept. Until then the
    /// workspaces do not answer unless the same read found the team folders
    /// listing whole and empty.
    team_folders_answered: std::sync::atomic::AtomicBool,
    /// Either listing answered since a listing was last accepted (set before
    /// each page's body is read, cleared when one is kept): a root name the
    /// mapping kept lacks may then be one the answer named, and a refusal of
    /// both listings no longer says the team has none.
    team_folders_progress: std::sync::atomic::AtomicBool,
    /// A discovery began with no mapping kept and no read of the listings
    /// has ended since (it was dropped before any answer): a refusal of
    /// both listings, which says neither is offered, still answers. Once a
    /// read ends without an answer, only a whole listing does.
    team_folders_discovery_open: bool,
    /// The team the discovery state above was learned of: another team is
    /// discovered from nothing.
    team_folders_team: Option<String>,
    /// Team folders removed from the live root whose trash can still be scanned.
    trashed_team_folders: Vec<(String, String)>,
    /// The last connection that ended (a disconnect, or the start of a
    /// connect), until a connect finds an account and team: see
    /// [`RetiredConnection`].
    retired_connection: Option<RetiredConnection>,
    /// Server profile identifier owning these OAuth tokens. Empty when the
    /// caller has not bound a profile (legacy singleton key path). Issue #214.
    profile_id: String,
    /// The pace WorkDrive accepts, shared by every connection of the process.
    /// A test gets one per connection, so tests do not wait on each other.
    pace: std::sync::Arc<ZohoPace>,
    /// How often, and after which backoff, a failed request is sent again.
    /// A test shortens the backoff.
    retry: HttpRetryConfig,
    /// Test-only base URL standing in for both the API domain and the upload
    /// server (`http://127.0.0.1:port`). Production paths never set it.
    #[cfg(test)]
    endpoint_override: Option<String>,
    /// Test-only access token for local HTTP fixtures (bypasses the vault).
    #[cfg(test)]
    test_access_token: Option<String>,
}

/// Pick rclone's `root_folder_id` from a completed `discover_team`.
///
/// rclone lists `GET /files/{root}/files`. The privatespace (My Folders)
/// id is that root. `discover_team`'s last fallback stores the *team* id
/// in `current_folder_id`; using it reproduces F6016, the failure this
/// helper exists to prevent. A `current_folder_id` that is not the team
/// id is a real folder and is kept.
fn rclone_root_folder_id_from_discovery(
    privatespace_id: Option<&str>,
    current_folder_id: &str,
    team_id: Option<&str>,
) -> Option<String> {
    if let Some(id) = privatespace_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    let current = current_folder_id.trim();
    if current.is_empty() {
        return None;
    }
    if team_id.map(str::trim) == Some(current) {
        return None;
    }
    Some(current.to_string())
}

impl ZohoWorkdriveProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: ZohoWorkdriveConfig) -> Self {
        // Build HTTP client with default Accept header required by Zoho JSON:API
        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert(ACCEPT, HeaderValue::from_static("application/vnd.api+json"));
        let client = reqwest::Client::builder()
            .user_agent(crate::providers::AEROFTP_USER_AGENT)
            .default_headers(default_headers)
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
            oauth_manager: OAuth2Manager::new(),
            client,
            connected: false,
            current_folder_id: String::new(),
            current_path: "/".to_string(),
            current_is_legacy_alias: false,
            folder_cache: HashMap::new(),
            team_id: None,
            privatespace_id: None,
            account_email: None,
            account_id: None,
            team_user_id: None,
            team_folders: Vec::new(),
            team_folders_source: None,
            team_folders_unread: false,
            team_folders_known_before: false,
            team_folders_answered: std::sync::atomic::AtomicBool::new(false),
            team_folders_progress: std::sync::atomic::AtomicBool::new(false),
            team_folders_discovery_open: false,
            team_folders_team: None,
            trashed_team_folders: Vec::new(),
            retired_connection: None,
            profile_id: String::new(),
            retry: HttpRetryConfig::default(),
            pace: if cfg!(test) {
                std::sync::Arc::new(ZohoPace::new())
            } else {
                ZohoPace::shared()
            },
            #[cfg(test)]
            endpoint_override: None,
            #[cfg(test)]
            test_access_token: None,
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

    /// Discover the privatespace (My Folders) id rclone needs as
    /// `root_folder_id`. Without it rclone lists `GET /files//files` and Zoho
    /// answers F6016. Uses the same team/privatespace walk as `connect`.
    pub async fn rclone_root_folder_id_for_export(
        profile_id: &str,
        client_id: &str,
        client_secret: &str,
        region: &str,
        user: Option<i64>,
    ) -> Option<String> {
        if profile_id.is_empty() {
            return None;
        }
        // Scope the OAuth manager to the captured account before discovery, so
        // a switch between capture and discovery cannot read another
        // account's token.
        let mut provider = Self::new(ZohoWorkdriveConfig::new(client_id, client_secret, region))
            .with_profile_id(profile_id)
            .with_credential_user(user);
        if provider.discover_team().await.is_err() {
            return None;
        }
        rclone_root_folder_id_from_discovery(
            provider.privatespace_id.as_deref(),
            &provider.current_folder_id,
            provider.team_id.as_deref(),
        )
    }

    /// Get OAuth config for token operations
    fn oauth_config(&self) -> OAuthConfig {
        OAuthConfig::zoho(
            &self.config.client_id,
            &self.config.client_secret,
            &self.config.region,
        )
        .with_profile_id(&self.profile_id)
    }

    /// Get authorization header with valid token
    ///
    /// Every WorkDrive request asks for this header just before it goes out,
    /// so this is where the requests keep to [`ZOHO_CALLS_PER_SECOND`]. The
    /// turn is taken once the token is in hand: taken before, the requests
    /// that waited on a token refresh would all go out together after it.
    async fn auth_header(&self) -> Result<HeaderValue, ProviderError> {
        use secrecy::ExposeSecret;
        #[cfg(test)]
        if let Some(token) = &self.test_access_token {
            let header = HeaderValue::from_str(&format!("Zoho-oauthtoken {token}"))
                .map_err(|_| ProviderError::Other("Invalid token characters".into()))?;
            self.pace.calls.acquire().await;
            return Ok(header);
        }
        let token = self
            .oauth_manager
            .get_valid_token(&self.oauth_config())
            .await?;
        // Zoho uses "Zoho-oauthtoken" format, but "Bearer" also works with newer APIs
        let header = HeaderValue::from_str(&format!("Zoho-oauthtoken {}", token.expose_secret()))
            .map_err(|_| ProviderError::Other("Invalid token characters".into()))?;
        self.pace.calls.acquire().await;
        Ok(header)
    }

    /// API base URL
    fn api_base(&self) -> String {
        #[cfg(test)]
        if let Some(base) = &self.endpoint_override {
            return format!("{base}/workdrive/api/v1");
        }
        self.config.api_base()
    }

    /// Each attempt takes a pacing turn and a fresh token before it is built.
    /// An HTTP 429 waits on WorkDrive's Retry-After, or 61 seconds when that
    /// header is absent. A connection refusal stays in the shared sender and
    /// reuses this attempt's token.
    async fn send_paced_upload<F, Fut>(
        &self,
        mut build: F,
        retry: &HttpRetryConfig,
    ) -> Result<reqwest::Response, ProviderError>
    where
        F: FnMut(HeaderValue) -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::RequestBuilder, ProviderError>>,
    {
        let mut remaining_retries = retry.max_retries;
        loop {
            let auth = self.auth_header().await?;
            let response = super::http_retry::send_rebuilt_async_with_budget(
                || build(auth.clone()),
                retry,
                |error| {
                    super::http_send_error(error, |error| {
                        ProviderError::ConnectionFailed(error.to_string())
                    })
                },
                false,
                &mut remaining_retries,
            )
            .await?;
            if response.status().as_u16() != 429 || remaining_retries == 0 {
                return Ok(response);
            }
            let wait = zoho_retry_wait(
                response.status(),
                zoho_retry_after(&response),
                retry.max_retries.saturating_sub(remaining_retries),
                retry,
            );
            drop(response);
            remaining_retries -= 1;
            debug!(
                retry = retry.max_retries.saturating_sub(remaining_retries),
                "Waiting on Zoho WorkDrive after HTTP 429"
            );
            if super::copy_stop::stopped_during(wait).await {
                return Err(ProviderError::Cancelled);
            }
        }
    }

    /// The region's download server, `https://<download domain>`.
    fn download_base(&self) -> String {
        #[cfg(test)]
        if let Some(base) = &self.endpoint_override {
            return format!("{base}/dl");
        }
        format!("https://{}", self.config.download_domain())
    }

    /// Stream upload endpoint on the region's upload server.
    fn stream_upload_url(&self, host: &str) -> String {
        #[cfg(test)]
        if let Some(base) = &self.endpoint_override {
            return format!("{base}/workdrive-api/v1/stream/upload");
        }
        format!("https://{host}/workdrive-api/v1/stream/upload")
    }

    /// Upload through the stream API of the upload server (Upload Large File
    /// API): the file is the raw request body, and name, folder and mode go in
    /// headers. The response lists only the files that were stored, so a
    /// success status with no file in it is a failure, not an upload.
    /// https://www.zoho.com/workdrive/developer/docs/api/v1/upload-large-file-250mb.html
    async fn stream_upload(
        &self,
        host: &str,
        parent_id: &str,
        file_name: &str,
        total_size: u64,
        cursor: &super::upload_cursor::SharedUploadCursor,
        progress: &super::upload_progress::UploadProgress,
    ) -> Result<(), ProviderError> {
        let url = self.stream_upload_url(host);
        let retry = self.retry.clone();
        let client = self.client.clone();
        let parent_id = parent_id.to_string();
        let filename = upload_filename_field(file_name);
        // Each attempt takes a pacing turn and mints a new upload-id. A 429
        // waits on WorkDrive's Retry-After, or 61 seconds when that header
        // is absent. A refused connection stays in the shared sender.
        let resp = self
            .send_paced_upload(
                |auth| {
                    let client = client.clone();
                    let url = url.clone();
                    let parent_id = parent_id.clone();
                    let filename = filename.clone();
                    async move {
                        let body = cursor
                            .attempt_body(progress, total_size)
                            .await
                            .map_err(ProviderError::IoError)?;
                        Ok(client
                            .post(&url)
                            .header(AUTHORIZATION, auth)
                            .header(ACCEPT, HeaderValue::from_static("application/json"))
                            .header(CONTENT_TYPE, "application/octet-stream")
                            .header(reqwest::header::CONTENT_LENGTH, total_size)
                            // "The name of the file should be URL encoded with UTF-8 Charset."
                            .header("x-filename", filename.clone())
                            .header("x-parent_id", parent_id.clone())
                            .header("upload-id", uuid::Uuid::new_v4().to_string())
                            .header("x-streammode", "1")
                            .header("x-override-name-exist", "true")
                            .body(body))
                    }
                },
                &retry,
            )
            .await?;

        let status = resp.status();
        let text = resp.text().await;
        if !status.is_success() {
            return Err(ProviderError::Other(format!(
                "Upload failed ({}): {}",
                status,
                sanitize_api_error(&text.unwrap_or_default())
            )));
        }
        let text = text.map_http_err(|e| body_broke_off("Upload failed", e))?;
        debug!(
            "Zoho WorkDrive stream upload response ({}): {}",
            status,
            log_preview(&text, 300)
        );
        if !stream_upload_stored(&text, file_name) {
            return Err(ProviderError::Other(format!(
                "Upload failed: Zoho WorkDrive accepted the stream upload of {file_name} but did not report it as stored"
            )));
        }
        Ok(())
    }

    // ── Zoho-specific trash management ─────────────────────────────────

    /// Helper: PATCH a single file/folder status (1=active, 51=trash, 61=delete)
    async fn patch_file_status(&self, file_id: &str, status: &str) -> Result<(), ProviderError> {
        let url = format!("{}/files/{}", self.api_base(), file_id);
        let body = serde_json::json!({
            "data": {
                "attributes": { "status": status },
                "type": "files"
            }
        });

        let resp = self
            .client
            .patch(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.api+json"),
            )
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        if !resp.status().is_success() {
            let status_code = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "PATCH status {} failed ({}): {}",
                status,
                status_code,
                sanitize_api_error(&text)
            )));
        }
        Ok(())
    }

    /// Helper: PATCH multiple files/folders status in batch (max 200 per Zoho API)
    async fn patch_files_status_batch(
        &self,
        file_ids: &[String],
        status: &str,
    ) -> Result<(), ProviderError> {
        if file_ids.is_empty() {
            return Ok(());
        }

        // Zoho allows max 200 objects per batch
        for chunk in file_ids.chunks(200) {
            let items: Vec<serde_json::Value> = chunk
                .iter()
                .map(|id| {
                    serde_json::json!({
                        "attributes": { "status": status },
                        "id": id,
                        "type": "files"
                    })
                })
                .collect();

            let body = serde_json::json!({ "data": items });
            let url = format!("{}/files", self.api_base());

            let resp = self
                .client
                .patch(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .header(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/vnd.api+json"),
                )
                .body(body.to_string())
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

            if !resp.status().is_success() {
                let status_code = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(ProviderError::Other(format!(
                    "Batch PATCH status {} failed ({}): {}",
                    status,
                    status_code,
                    sanitize_api_error(&text)
                )));
            }
        }
        Ok(())
    }

    /// Permanently delete a file/folder (must be in trash first)
    pub async fn permanent_delete(&self, file_id: &str) -> Result<(), ProviderError> {
        info!("Zoho WorkDrive permanent delete: {}", file_id);
        self.patch_file_status(file_id, "61").await?;
        info!("Permanently deleted: {}", file_id);
        Ok(())
    }

    /// Permanently delete multiple files/folders in batch (max 200 per request)
    pub async fn permanent_delete_batch(&self, file_ids: &[String]) -> Result<(), ProviderError> {
        info!(
            "Zoho WorkDrive permanent delete batch: {} items",
            file_ids.len()
        );
        self.patch_files_status_batch(file_ids, "61").await?;
        info!("Permanently deleted {} items", file_ids.len());
        Ok(())
    }

    /// Restore a file/folder from trash to its original location
    pub async fn restore_from_trash(&self, file_id: &str) -> Result<(), ProviderError> {
        info!("Zoho WorkDrive restore from trash: {}", file_id);
        self.patch_file_status(file_id, "1").await?;
        info!("Restored from trash: {}", file_id);
        Ok(())
    }

    /// Restore multiple files/folders from trash in batch (max 200 per request)
    pub async fn restore_from_trash_batch(&self, file_ids: &[String]) -> Result<(), ProviderError> {
        info!("Zoho WorkDrive restore batch: {} items", file_ids.len());
        self.patch_files_status_batch(file_ids, "1").await?;
        info!("Restored {} items from trash", file_ids.len());
        Ok(())
    }

    /// List trashed files from privatespace and team folders (with pagination)
    pub async fn list_trash(&self) -> Result<Vec<RemoteEntry>, ProviderError> {
        let mut results = Vec::new();
        let page_limit = 50;

        // List privatespace trash (paginated)
        if let Some(ref ps_id) = self.privatespace_id {
            let mut offset = 0;
            loop {
                let url = format!(
                    "{}/privatespace/{}/trashedfiles?page%5Blimit%5D={}&page%5Boffset%5D={}",
                    self.api_base(),
                    ps_id,
                    page_limit,
                    offset
                );
                info!("Zoho WorkDrive list trash: GET {}", url);

                let resp = self
                    .client
                    .get(&url)
                    .header(AUTHORIZATION, self.auth_header().await?)
                    .send()
                    .await
                    .map_http_err(|e| {
                        ProviderError::ConnectionFailed(e.without_url().to_string())
                    })?;

                if !resp.status().is_success() {
                    break;
                }

                let body = resp.text().await.unwrap_or_default();
                if let Ok(parsed) = serde_json::from_str::<JsonApiListResponse<FileResource>>(&body)
                {
                    let count = parsed.data.len();
                    info!(
                        "Zoho WorkDrive trash (privatespace): {} items at offset {}",
                        count, offset
                    );
                    for file in &parsed.data {
                        results.push(self.to_remote_entry(file, "[Trash]"));
                    }
                    if count < page_limit {
                        break; // Last page
                    }
                    offset += count;
                } else {
                    break;
                }
            }
        }

        // List team folder trash (paginated). A deleted root stays scannable.
        let discovered: Vec<(String, String)> = self
            .team_folders
            .iter()
            .chain(self.trashed_team_folders.iter())
            .cloned()
            .collect();
        for tf in &discovered {
            let mut offset = 0;
            loop {
                let url = format!(
                    "{}/teamfolders/{}/trashedfiles?page%5Blimit%5D={}&page%5Boffset%5D={}",
                    self.api_base(),
                    tf.0,
                    page_limit,
                    offset
                );

                let resp = self
                    .client
                    .get(&url)
                    .header(AUTHORIZATION, self.auth_header().await?)
                    .send()
                    .await;

                let resp = match resp {
                    Ok(r) if r.status().is_success() => r,
                    _ => break,
                };

                let body = resp.text().await.unwrap_or_default();
                if let Ok(parsed) = serde_json::from_str::<JsonApiListResponse<FileResource>>(&body)
                {
                    let count = parsed.data.len();
                    info!(
                        "Zoho WorkDrive trash (team folder {}): {} items at offset {}",
                        tf.1, count, offset
                    );
                    for file in &parsed.data {
                        results.push(self.to_remote_entry(file, &format!("[Trash/{}]", tf.1)));
                    }
                    if count < page_limit {
                        break; // Last page
                    }
                    offset += count;
                } else {
                    break;
                }
            }
        }

        info!("Zoho WorkDrive total trash items: {}", results.len());
        Ok(results)
    }

    // ── Zoho-specific label management ─────────────────────────────────

    // ── MCP-parity tools ──────────────────────────────────────────────────

    /// List all share links for a file/folder (MCP parity: getFileShareLinks)
    pub async fn get_file_share_links(
        &mut self,
        path: &str,
    ) -> Result<Vec<ZohoShareLink>, ProviderError> {
        let file_id = self.resolve_file_id(path).await?;

        let url = format!("{}/files/{}/links", self.api_base(), file_id);
        info!(
            "Zoho WorkDrive get share links: GET {} for file {}",
            url, file_id
        );

        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let status = resp.status();
        let resp_body = resp.text().await;

        if !status.is_success() {
            return Err(ProviderError::Other(format!(
                "Get share links failed ({}): {}",
                status,
                sanitize_api_error(&resp_body.unwrap_or_default())
            )));
        }
        let resp_body = resp_body.map_http_err(|e| body_broke_off("Get share links failed", e))?;

        let parsed: JsonApiListResponse<ZohoShareLink> =
            serde_json::from_str(&resp_body).map_err(|e| {
                ProviderError::ParseError(format!(
                    "Parse share links: {}",
                    super::json_parse_error(&e)
                ))
            })?;

        info!("Found {} share link(s) for {}", parsed.data.len(), path);
        Ok(parsed.data)
    }

    /// Delete an external share link by ID (MCP parity: deleteExternalShareLink)
    pub async fn delete_share_link(&self, link_id: &str) -> Result<(), ProviderError> {
        let url = format!("{}/links/{}", self.api_base(), link_id);
        info!("Zoho WorkDrive delete share link: DELETE {}", url);

        let resp = self
            .client
            .delete(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.api+json"),
            )
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let status_code = resp.status().as_u16();
        if status_code != 200 && status_code != 204 {
            let resp_body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Delete share link failed ({}): {}",
                status_code,
                sanitize_api_error(&resp_body)
            )));
        }

        info!("Deleted share link {}", link_id);
        Ok(())
    }

    /// Create a native Zoho document (MCP parity: createNativeDocument)
    /// doc_type: "zw" (Writer), "zs" (Sheet), "zp" (Show/Presentation)
    pub async fn create_native_document(
        &mut self,
        name: &str,
        doc_type: &str,
        folder_path: &str,
    ) -> Result<String, ProviderError> {
        // Validate doc_type
        let zoho_type = match doc_type {
            "writer" | "zw" => "zw",
            "sheet" | "zs" => "zs",
            "show" | "presentation" | "zp" => "zp",
            _ => {
                return Err(ProviderError::Other(format!(
                    "Invalid document type '{}'. Use: writer/zw, sheet/zs, show/zp",
                    doc_type
                )))
            }
        };

        // Resolve parent folder
        let parent_id = self
            .parent_folder_id(folder_path.starts_with('/'), folder_path.trim_matches('/'))
            .await?;

        let body = serde_json::json!({
            "data": {
                "attributes": {
                    "name": name,
                    "parent_id": parent_id,
                    "service_type": zoho_type
                },
                "type": "files"
            }
        });

        let url = format!("{}/files", self.api_base());
        info!(
            "Zoho WorkDrive create native doc '{}' (type {}): POST {}",
            name, zoho_type, url
        );

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.api+json"),
            )
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let status = resp.status();
        let resp_body = resp.text().await;

        if !status.is_success() {
            return Err(ProviderError::Other(format!(
                "Create native document failed ({}): {}",
                status,
                sanitize_api_error(&resp_body.unwrap_or_default())
            )));
        }
        let resp_body =
            resp_body.map_http_err(|e| body_broke_off("Create native document failed", e))?;

        // Parse response to get the created file's permalink/URL
        let parsed: serde_json::Value = serde_json::from_str(&resp_body).map_err(|e| {
            ProviderError::ParseError(format!(
                "Parse create doc response: {}",
                super::json_parse_error(&e)
            ))
        })?;

        let permalink = parsed["data"]["attributes"]["permalink"]
            .as_str()
            .unwrap_or("");

        let file_id = parsed["data"]["id"].as_str().unwrap_or("unknown");

        info!(
            "Created native Zoho document '{}' (id: {}, type: {})",
            name, file_id, zoho_type
        );
        Ok(if permalink.is_empty() {
            file_id.to_string()
        } else {
            permalink.to_string()
        })
    }

    /// Resolve a file path to its Zoho ID (helper that splits parent/file)
    async fn resolve_file_id(&mut self, path: &str) -> Result<String, ProviderError> {
        Ok(self.resolve_item(path).await?.id)
    }

    /// The file or folder that is at `path`.
    async fn resolve_item(&mut self, path: &str) -> Result<FileResource, ProviderError> {
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let (_parent_id, found) = self
            .find_in_parent(path_is_absolute, parent_path, file_name)
            .await?;

        found.ok_or_else(|| ProviderError::NotFound(path.to_string()))
    }

    /// Move the item `id`, found at `path`, to the trash and forget the path.
    async fn trash_at(&mut self, path: &str, id: &str) -> Result<(), ProviderError> {
        let trashed = self.trash_by_id(id).await;
        // Also after an error: the answer can be lost after the move was made.
        self.forget_folder(path);
        trashed?;
        info!("Moved to trash: {}", path);
        // The live root must stop offering this team folder. Its id stays
        // available to the trash scan, which lists teamfolders/{id}/trashedfiles.
        self.retire_discovered_team_folder(id);
        Ok(())
    }

    /// Check if authenticated
    pub fn is_authenticated(&self) -> bool {
        #[cfg(test)]
        if self.test_access_token.is_some() {
            return true;
        }
        self.oauth_manager
            .has_tokens(OAuthProvider::ZohoWorkdrive, &self.profile_id)
    }

    /// Discover team ID and privatespace root folder
    async fn discover_team(&mut self) -> Result<(), ProviderError> {
        #[cfg(test)]
        if let Some(fixture) = discovery_test_fixture() {
            // An export captured its account before this call; the active
            // account may have moved since. Move it to the fixture's
            // account, record which account the manager is bound to (the
            // one just made active when it is not), then return before any
            // request.
            if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
                let _ = crate::user_partitions::cli_set_active_user(&store, fixture.active_user);
            }
            let bound = self
                .oauth_manager
                .bound_credential_user()
                .unwrap_or(fixture.active_user);
            discovery_test_record(bound);
            return Ok(());
        }
        // Step 1: Get user info and user ID
        let user_url = format!("{}/users/me", self.api_base());
        info!("Zoho WorkDrive: GET {}", user_url);
        let resp = self
            .client
            .get(&user_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let mut user_id: Option<String> = None;
        if resp.status().is_success() {
            if let Ok(body) = resp.json::<JsonApiResponse<UserResource>>().await {
                self.account_email = body.data.attributes.email_id.clone();
                self.account_id = Some(body.data.id.clone());
                user_id = Some(body.data.id.clone());
                info!(
                    "Zoho WorkDrive user: {} ({}), edition: {}",
                    body.data.attributes.email_id.as_deref().unwrap_or("?"),
                    body.data.id,
                    body.data.attributes.edition.as_deref().unwrap_or("?")
                );
            }
        } else {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            debug!("Zoho WorkDrive /users/me failed ({}): {}", status, text);
        }

        // Step 2: Get teams: try /teams first, then /users/{id}/teams as fallback
        let teams_url = format!("{}/teams", self.api_base());
        info!("Zoho WorkDrive: GET {}", teams_url);
        let resp = self
            .client
            .get(&teams_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let team = if resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            debug!(
                "Zoho WorkDrive /teams response: {}",
                log_preview(&body, 500)
            );
            match serde_json::from_str::<JsonApiListResponse<TeamResource>>(&body) {
                Ok(teams) if !teams.data.is_empty() => teams.data.into_iter().next(),
                Ok(_) => {
                    info!(
                        "Zoho WorkDrive /teams returned empty list, trying user-specific endpoint"
                    );
                    None
                }
                Err(e) => {
                    info!(
                        "Zoho WorkDrive /teams parse error: {}",
                        super::json_parse_error(&e)
                    );
                    None
                }
            }
        } else {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            debug!(
                "Zoho WorkDrive /teams failed ({}): {}",
                status,
                log_preview(&text, 500)
            );
            None
        };

        // Fallback: try /users/{user_id}/teams
        let team: Option<TeamResource> = if team.is_some() {
            team
        } else if let Some(ref uid) = user_id {
            let user_teams_url = format!("{}/users/{}/teams", self.api_base(), uid);
            info!("Zoho WorkDrive: GET {} (fallback)", user_teams_url);
            let resp = self
                .client
                .get(&user_teams_url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

            if resp.status().is_success() {
                let body = resp.text().await.unwrap_or_default();
                debug!(
                    "Zoho WorkDrive /users/{}/teams response: {}",
                    uid,
                    log_preview(&body, 500)
                );
                match serde_json::from_str::<JsonApiListResponse<TeamResource>>(&body) {
                    Ok(teams) => teams.data.into_iter().next(),
                    Err(e) => {
                        info!("Zoho WorkDrive /users/{}/teams parse error: {}", uid, e);
                        None
                    }
                }
            } else {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                debug!(
                    "Zoho WorkDrive /users/{}/teams failed ({}): {}",
                    uid,
                    status,
                    log_preview(&text, 500)
                );
                None
            }
        } else {
            None
        };

        // No team unit at all: personal / no-team account (rclone PERSONAL path).
        // The privatespace (My Folders) of the ZUID is then the whole account root,
        // so discovery continues there instead of failing.
        let team = match team {
            Some(team) => team,
            None => {
                let uid = user_id.clone().ok_or_else(|| {
                    ProviderError::Other(NO_TEAM_NO_PRIVATESPACE_ERROR.to_string())
                })?;
                info!(
                    "Zoho WorkDrive: no teams; trying personal privatespace for ZUID {}",
                    uid
                );
                self.team_id = None;
                // Personal accounts have no team-scoped user id: the ZUID plays
                // that role for the endpoints that need one (labels, privatespace).
                self.team_user_id = Some(uid.clone());
                if self.discover_privatespace(&uid).await? {
                    info!("Zoho WorkDrive: connected as personal account (no team)");
                    return Ok(());
                }
                return Err(ProviderError::Other(
                    NO_TEAM_NO_PRIVATESPACE_ERROR.to_string(),
                ));
            }
        };

        self.team_id = Some(team.id.clone());
        info!(
            "Zoho WorkDrive team: {} ({})",
            team.attributes.name, team.id
        );

        // Step 3: Get team-specific user ID (different from ZUID)
        // rclone flow: /teams/{teamID}/currentuser → teamUserID
        let cu_url = format!("{}/teams/{}/currentuser", self.api_base(), team.id);
        info!("Zoho WorkDrive: GET {}", cu_url);
        let resp = self
            .client
            .get(&cu_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let team_user_id = if resp.status().is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            debug!(
                "Zoho WorkDrive /currentuser response: {}",
                log_preview(&body_text, 500)
            );
            match serde_json::from_str::<JsonApiResponse<TeamCurrentUserResource>>(&body_text) {
                Ok(cu) => {
                    info!("Zoho WorkDrive teamUserID: {}", cu.data.id);
                    Some(cu.data.id)
                }
                Err(e) => {
                    info!(
                        "Zoho WorkDrive /currentuser parse error: {}",
                        super::json_parse_error(&e)
                    );
                    None
                }
            }
        } else {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            debug!(
                "Zoho WorkDrive /currentuser failed ({}): {}",
                status,
                log_preview(&text, 300)
            );
            None
        };
        self.team_user_id = team_user_id.clone();

        // Step 4: Get privatespace (My Folders) root using teamUserID
        // rclone flow: /users/{teamUserID}/privatespace → root folder ID
        let ps_user_id = team_user_id
            .clone()
            .or_else(|| user_id.clone())
            .unwrap_or_else(|| team.id.clone());
        if self.discover_privatespace(&ps_user_id).await? {
            self.discover_team_folders(&team.id).await;
            return Ok(());
        }

        // Last fallback: use team ID as root
        self.current_folder_id = team.id.clone();
        self.folder_cache.insert("/".to_string(), team.id.clone());

        // Continue to fetch team folders (don't return early)
        self.discover_team_folders(&team.id).await;

        Ok(())
    }

    /// Resolve the privatespace (My Folders) root for `user_id` and make it the
    /// current root. Returns `false` when the endpoint fails or returns no
    /// workspace, so the caller can fall back (team accounts) or report a
    /// precise error (personal accounts).
    async fn discover_privatespace(&mut self, user_id: &str) -> Result<bool, ProviderError> {
        // Another account's or team's root is not this one's: a lookup that
        // finds none leaves none.
        self.privatespace_id = None;
        let private_url = format!("{}/users/{}/privatespace", self.api_base(), user_id);
        info!("Zoho WorkDrive: GET {}", private_url);
        let resp = self
            .client
            .get(&private_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            // A rate limit or a server error is no answer: a private space
            // read as absent would connect without it.
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                return Err(ProviderError::ServerError(format!(
                    "Zoho WorkDrive private space lookup failed: HTTP {status}, try again"
                )));
            }
            // An authorization refused says nothing of the private space: read
            // as absent, the connection would go on without My Folders.
            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(ProviderError::AuthenticationFailed(
                    "Zoho WorkDrive refused the private space lookup (HTTP 401): sign in to \
                     Zoho WorkDrive again"
                        .into(),
                ));
            }
            let text = resp.text().await.unwrap_or_default();
            debug!(
                "Zoho WorkDrive /users/{}/privatespace failed ({}): {}",
                user_id,
                status,
                log_preview(&text, 300)
            );
            return Ok(false);
        }

        // An answer cut short says nothing of the private space either.
        let body_text = resp.text().await.map_http_err(|e| {
            ProviderError::ConnectionFailed(format!(
                "Zoho WorkDrive private space lookup was cut short ({}), try again",
                e.without_url()
            ))
        })?;
        debug!(
            "Zoho WorkDrive privatespace response: {}",
            log_preview(&body_text, 500)
        );

        match parse_privatespace_id(&body_text) {
            Err(()) => Err(ProviderError::ParseError(format!(
                "Zoho WorkDrive answered the private space lookup with {} bytes that are no \
                 private space listing, try again",
                body_text.len()
            ))),
            Ok(Some(id)) => {
                self.privatespace_id = Some(id.clone());
                self.current_folder_id = id.clone();
                self.folder_cache.insert("/".to_string(), id);
                info!(
                    "Zoho WorkDrive privatespace root: {}",
                    self.current_folder_id
                );
                Ok(true)
            }
            Ok(None) => {
                info!("Zoho WorkDrive lists no private space for this user");
                Ok(false)
            }
        }
    }

    /// Storage quota for a personal account (no team unit): `/teams/{id}` does
    /// not exist there, so quota is read from the user record. Fields Zoho
    /// leaves out stay 0: the plan behind the account is not known here.
    async fn personal_storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let url = format!("{}/users/me", self.api_base());
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        // A failed request says nothing of the quota: an error, not zeros.
        if !resp.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Storage info failed: {}",
                resp.status()
            )));
        }
        let body = resp.text().await.map_http_err(|e| {
            ProviderError::Other(format!("Read user response: {}", e.without_url()))
        })?;
        let raw: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
        })?;
        let used = find_byte_amount_by_keys(&raw, ZOHO_USED_QUOTA_KEYS).unwrap_or(0);
        let mut total = find_byte_amount_by_keys(&raw, ZOHO_TOTAL_QUOTA_KEYS).unwrap_or(0);
        if total > 0 && used > total {
            total = used;
        }

        Ok(StorageInfo {
            used,
            total,
            free: total.saturating_sub(used),
            versioning_bytes: None,
        })
    }

    /// Discover team folders and keep them as the root's team folders. A
    /// listing that could not be read whole changes nothing kept; with no
    /// mapping kept yet it leaves the team folders unread, which refuses a
    /// root name that is not a known team folder instead of reading it as a
    /// private folder (see [`Self::confirmed_team_folder`]). With no mapping
    /// kept, a discovery in progress counts as unread until it ends: dropped
    /// half way (a connect cancelled between pages), it leaves the team
    /// folders unread, not read as none.
    async fn discover_team_folders(&mut self, team_id: &str) {
        if self
            .team_folders_team
            .as_deref()
            .is_some_and(|known| known != team_id)
        {
            self.forget_team_folders();
        }
        self.team_folders_team = Some(team_id.to_string());
        if self.team_folders_source.is_none() && !self.team_folders_unread {
            self.team_folders_unread = true;
            self.team_folders_discovery_open = true;
        }
        match self.fetch_team_folders(team_id).await {
            Ok(Some(listing)) if self.answers_for_the_team_folders(&listing) => {
                self.keep_team_folders(listing.source, listing.found)
            }
            Ok(None) => {
                self.settle_on_refusal();
            }
            // Not read whole, or the workspaces after a team folders listing
            // that named team folders and broke off: no answer, unread while
            // no mapping is kept.
            Ok(Some(_)) | Err(TeamFoldersUnread) => self.team_folders_discovery_open = false,
        }
    }

    /// Whether a root name the mapping kept lacks may be a team folder: the
    /// team folders were never read whole, or a listing has answered since
    /// the mapping was kept (see `team_folders_progress`) and was not read
    /// whole and accepted.
    fn team_folders_unknown(&self) -> bool {
        self.team_folders_unread
            || self
                .team_folders_progress
                .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The mapping kept was read from the workspaces, and the team folders
    /// listing has since answered and was not read whole: a name it has is
    /// not known to be the one the path names either.
    fn kept_workspaces_in_doubt(&self) -> bool {
        self.team_folders_source == Some(TeamFolderSource::Workspaces)
            && self
                .team_folders_answered
                .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A refusal of both listings (neither offered) answers only for a
    /// discovery dropped before any read ended and before either listing
    /// answered: the team then has no team folders. True when it answered.
    fn settle_on_refusal(&mut self) -> bool {
        let progress = self
            .team_folders_progress
            .load(std::sync::atomic::Ordering::SeqCst);
        if !self.team_folders_discovery_open || progress {
            return false;
        }
        self.team_folders_unread = false;
        self.team_folders_discovery_open = false;
        true
    }

    /// Forget what discovery learned of a team, at the end of its session:
    /// another team, or the same one later, is discovered from nothing.
    fn forget_team_folders(&mut self) {
        self.team_folders.clear();
        self.team_folders_source = None;
        self.team_folders_unread = false;
        self.team_folders_known_before = false;
        self.team_folders_discovery_open = false;
        self.team_folders_answered
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.team_folders_progress
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.team_folders_team = None;
        self.trashed_team_folders.clear();
    }

    /// When the team folders were never read whole, or a workspaces mapping
    /// kept no longer rules out a team folder (see
    /// [`Self::team_folders_unknown`]), read them again: true once they are
    /// read, false while they stay unread. A later refusal of
    /// both listings is not an answer: an offered listing that broke off
    /// showed the team has folders, so a root name stays unknown rather
    /// than be read as a private folder's.
    async fn reread_team_folders_if_unread(&mut self) -> bool {
        if !self.team_folders_unknown() {
            return true;
        }
        let Some(team) = self.team_id.clone() else {
            return false;
        };
        match self.fetch_team_folders(&team).await {
            Ok(Some(listing)) if self.answers_for_the_team_folders(&listing) => {
                self.keep_team_folders(listing.source, listing.found);
                true
            }
            Ok(None) if self.settle_on_refusal() => true,
            Ok(_) | Err(TeamFoldersUnread) => {
                self.team_folders_discovery_open = false;
                false
            }
        }
    }

    /// Whether a listing read whole answers for the team folders. The
    /// workspaces read in place of the team folders listing (it refused) say
    /// nothing about team folders kept from it, nor about the ones it may
    /// have listed when it answered and broke off (or was dropped), unless
    /// the same read found the team folders listing whole and empty.
    fn answers_for_the_team_folders(&self, listing: &TeamFolderListing) -> bool {
        // No workspaces, the team folders listing not offered, say nothing
        // of the team folders the same account and team had before.
        if self.team_folders_known_before
            && listing.source == TeamFolderSource::Workspaces
            && listing.found.is_empty()
        {
            return false;
        }
        // A team folders listing read whole and empty, the workspaces
        // refused, says nothing about a workspaces mapping kept: a refusal
        // may deny the listing of workspaces that still exist.
        if self.team_folders_source == Some(TeamFolderSource::Workspaces)
            && listing.source == TeamFolderSource::TeamFolders
            && listing.found.is_empty()
        {
            return false;
        }
        listing.source == TeamFolderSource::TeamFolders
            || listing.team_folders_whole
            || (self.team_folders_source != Some(TeamFolderSource::TeamFolders)
                && !self
                    .team_folders_answered
                    .load(std::sync::atomic::Ordering::SeqCst))
    }

    /// A connection to act in: none after a connect that failed (or after
    /// a disconnect), where an operation would act in a root forgotten.
    fn require_root(&self) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        Ok(())
    }

    /// End the connection: what it learned of its team goes to
    /// [`Self::retired_connection`]. Only an established connection is
    /// retired: a connect that failed, or was cancelled after it found its
    /// account and team, keeps the one retired before it, whose trashed team
    /// folders it never took.
    fn retire_connection(&mut self) {
        if let (true, Some(account_id), Some(team_id)) = (
            self.connected,
            self.account_id.clone(),
            self.team_id.clone(),
        ) {
            self.retired_connection = Some(RetiredConnection {
                account_id,
                team_id,
                trashed_team_folders: std::mem::take(&mut self.trashed_team_folders),
                had_team_folders: !self.team_folders.is_empty() || self.team_folders_unknown(),
            });
        }
        self.forget_connection();
    }

    /// Forget what a connection learned: the account, the root, the team,
    /// the private space and the team folders. Not connected until a
    /// connect succeeds.
    fn forget_connection(&mut self) {
        self.connected = false;
        self.account_email = None;
        self.account_id = None;
        self.team_user_id = None;
        self.current_is_legacy_alias = false;
        self.current_path = "/".to_string();
        self.current_folder_id.clear();
        self.folder_cache.clear();
        self.team_id = None;
        self.privatespace_id = None;
        self.forget_team_folders();
    }

    /// Keep `found` (from `source`) as the team folders, in place of the
    /// ones kept before, whose cached root paths go with them.
    fn keep_team_folders(&mut self, source: TeamFolderSource, found: Vec<(String, String)>) {
        for (id, name) in std::mem::take(&mut self.team_folders) {
            let key = format!("/{name}");
            if self.folder_cache.get(&key) == Some(&id) {
                self.folder_cache.remove(&key);
            }
        }
        for (id, name) in &found {
            self.folder_cache.insert(format!("/{name}"), id.clone());
        }
        self.team_folders = found;
        self.team_folders_source = Some(source);
        self.team_folders_unread = false;
        self.team_folders_discovery_open = false;
        self.team_folders_answered
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.team_folders_progress
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// The team folders of `team_id` and where they were read, changing
    /// nothing kept (a refresh dropped half way leaves the mapping as it
    /// was). `Ok(None)` when neither listing is offered (a refusal of its
    /// first page); [`TeamFoldersUnread`] when one was offered and could not
    /// be read whole: a page that failed or broke off, a server error, a
    /// limit reached. That is not an empty team, and no name may be read as
    /// a private folder's on it.
    /// Primary: GET /teams/{teamID}/teamfolders (documented endpoint)
    /// Fallback: GET /teams/{teamID}/workspaces (workspaces as virtual folders)
    async fn fetch_team_folders(
        &self,
        team_id: &str,
    ) -> Result<Option<TeamFolderListing>, TeamFoldersUnread> {
        let mut found = Vec::new();
        let mut team_folders_whole = false;
        // Primary: GET /teams/{teamId}/teamfolders, every page of it: a team
        // folder renamed on a later page is not read as gone. A first page
        // that does not answer falls back to the workspaces; a later one
        // that does not answer changes nothing kept.
        let mut offset = 0usize;
        let mut read = 0u64;
        for page in 0.. {
            if page >= TEAM_FOLDER_MAX_PAGES {
                info!(
                    "Zoho WorkDrive: team folders did not end within {TEAM_FOLDER_MAX_PAGES} pages"
                );
                return Err(TeamFoldersUnread);
            }
            let tf_url = format!(
                "{}/teams/{}/teamfolders?page%5Blimit%5D={TEAM_FOLDER_PAGE_LIMIT}&page%5Boffset%5D={offset}",
                self.api_base(),
                team_id
            );
            info!("Zoho WorkDrive: GET team folders, page {}", page + 1);
            let auth = match self.auth_header().await {
                Ok(h) => h,
                Err(e) => {
                    info!("Zoho WorkDrive: auth error for team folders: {}", e);
                    return Err(TeamFoldersUnread);
                }
            };
            let resp = match self
                .client
                .get(&tf_url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    info!(
                        "Zoho WorkDrive: team folders request failed: {}",
                        e.without_url()
                    );
                    return Err(TeamFoldersUnread);
                }
            };
            // The status first: a refusal is not read, and an answer is
            // read up to the listing caps, a page and the whole.
            let status = resp.status();
            // An answer offered, then dropped or cut off while its body is
            // read, may have named team folders.
            if status.is_success() {
                self.team_folders_answered
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.team_folders_progress
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let body = if status.is_success() {
                super::version_listing_text_with(resp, |e| body_broke_off("Team folders page", e))
                    .await
                    .ok()
            } else {
                None
            };
            let body = match body {
                Some(body) => body,
                None if page > 0 => {
                    info!(
                        "Zoho WorkDrive: team folders page {} unread ({status})",
                        page + 1
                    );
                    return Err(TeamFoldersUnread);
                }
                // A first page the server does not offer: the workspaces
                // may be. A rate limit, an authorization that failed, a
                // server error or a body that broke off is no answer.
                None if team_listing_not_offered(status) => {
                    debug!("Zoho WorkDrive teamfolders not offered ({status})");
                    break;
                }
                None => {
                    info!(
                        "Zoho WorkDrive: team folders page {} unread ({status})",
                        page + 1
                    );
                    return Err(TeamFoldersUnread);
                }
            };
            read += body.len() as u64;
            if read > super::VERSION_LISTING_MAX_TOTAL_BYTES {
                info!("Zoho WorkDrive: team folders past {read} bytes, given up");
                return Err(TeamFoldersUnread);
            }
            let Ok(tfs) = serde_json::from_str::<JsonApiListResponse<TeamFolderResource>>(&body)
            else {
                // An answer that does not parse is no answer, on the first
                // page as on any other: it is not an empty team.
                info!("Zoho WorkDrive: team folders page {} unparsable", page + 1);
                return Err(TeamFoldersUnread);
            };
            let count = tfs.data.len();
            for tf in tfs.data {
                info!(
                    "Zoho WorkDrive team folder: {} ({})",
                    tf.attributes.name, tf.id
                );
                found.push((tf.id, tf.attributes.name));
            }
            if count < TEAM_FOLDER_PAGE_LIMIT {
                team_folders_whole = true;
                break;
            }
            offset += count;
        }
        if !found.is_empty() {
            info!("Zoho WorkDrive discovered {} team folders", found.len());
            return Ok(Some(TeamFolderListing {
                source: TeamFolderSource::TeamFolders,
                found,
                team_folders_whole,
            }));
        }

        // Fallback: use workspaces as team folders (they appear as "Cartelle
        // Team" in the UI), every page of them as for a folder
        // ([`next_page_cursor`]): a workspace on a later page is not read
        // as absent, and its name as a private folder's.
        let base = format!("{}/teams/{}/workspaces", self.api_base(), team_id);
        let mut next: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            if seen.len() >= TEAM_FOLDER_MAX_PAGES {
                info!(
                    "Zoho WorkDrive: workspaces did not end within {TEAM_FOLDER_MAX_PAGES} pages"
                );
                return Err(TeamFoldersUnread);
            }
            let ws_url = match &next {
                Some(cursor) => format!("{base}?page%5Bnext%5D={}", urlencoding::encode(cursor)),
                None => base.clone(),
            };
            info!(
                "Zoho WorkDrive: GET workspaces, page {} (fallback: treating workspaces as team folders)",
                seen.len() + 1
            );
            let auth = self.auth_header().await.map_err(|_| TeamFoldersUnread)?;
            let resp = match self
                .client
                .get(&ws_url)
                .header(AUTHORIZATION, auth)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    info!(
                        "Zoho WorkDrive: workspaces request failed: {}",
                        e.without_url()
                    );
                    return Err(TeamFoldersUnread);
                }
            };
            let status = resp.status();
            if !status.is_success() {
                debug!("Zoho WorkDrive workspaces failed ({status})");
                if seen.is_empty() && team_listing_not_offered(status) {
                    // The team folders listing read whole and empty is an
                    // answer: no team folders, and no workspaces offered.
                    if team_folders_whole {
                        return Ok(Some(TeamFolderListing {
                            source: TeamFolderSource::TeamFolders,
                            found,
                            team_folders_whole,
                        }));
                    }
                    return Ok(None);
                }
                return Err(TeamFoldersUnread);
            }
            // As for a team folders page: an answer offered may have named
            // workspaces.
            self.team_folders_progress
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let body =
                super::version_listing_text_with(resp, |e| body_broke_off("Workspaces page", e))
                    .await
                    .map_err(|_| TeamFoldersUnread)?;
            read += body.len() as u64;
            if read > super::VERSION_LISTING_MAX_TOTAL_BYTES {
                info!("Zoho WorkDrive: workspaces past {read} bytes, given up");
                return Err(TeamFoldersUnread);
            }

            // Only a listing that parsed (an empty one included) replaces the
            // team folders kept: an unreadable body is no answer.
            let Ok(ws_page) = serde_json::from_str::<WorkspacePage>(&body) else {
                info!(
                    "Zoho WorkDrive: workspaces answer of {} bytes unparsable: team folders kept",
                    body.len()
                );
                return Err(TeamFoldersUnread);
            };
            let cursor = match next_page_cursor(ws_page.links.as_ref(), ws_page.data.len()) {
                Ok(cursor) => cursor,
                Err(e) => {
                    info!("Zoho WorkDrive: workspaces: {e}: team folders kept");
                    return Err(TeamFoldersUnread);
                }
            };
            for ws in ws_page.data {
                info!(
                    "Zoho WorkDrive workspace as team folder: {} ({})",
                    ws.attributes.name, ws.id
                );
                found.push((ws.id, ws.attributes.name));
            }
            match cursor {
                Some(cursor) if seen.insert(cursor.clone()) => next = Some(cursor),
                Some(_) => {
                    info!(
                        "Zoho WorkDrive: workspaces pagination did not advance: team folders kept"
                    );
                    return Err(TeamFoldersUnread);
                }
                None => break,
            }
        }

        info!(
            "Zoho WorkDrive discovered {} team folders (via workspaces)",
            found.len()
        );
        Ok(Some(TeamFolderListing {
            source: TeamFolderSource::Workspaces,
            found,
            team_folders_whole,
        }))
    }

    /// Send one WorkDrive request at the pace WorkDrive accepts. `listing` is
    /// the folder a listing reads, which takes a turn in [`FolderListings`].
    /// `build` gets the authorization header, asked again for every attempt.
    /// A 429, and a 5xx when `resend` says so, is sent again up to three
    /// times, after [`zoho_retry_wait`].
    async fn send_api(
        &self,
        listing: Option<&str>,
        resend: Resend,
        build: impl Fn(HeaderValue) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ProviderError> {
        let config = self.retry.clone();
        // This loop owns the retries; the shared sender still pays the CLI's
        // tpslimit and records each attempt's time to first byte.
        let single_attempt = HttpRetryConfig {
            max_retries: 0,
            ..config.clone()
        };
        let mut retries = 0;
        loop {
            let auth = self.auth_header().await?;
            // A listing takes its folder's turn as it goes out, after the
            // account's pace and the token, so the window counts sends.
            if let Some(folder) = listing {
                let listings = &self.pace.listings;
                if let Some(wait) = listings.reserve(folder, tokio::time::Instant::now()) {
                    debug!(
                        "Zoho WorkDrive: folder {} listed {} times in {:?}, next listing in {:?}",
                        folder, listings.limit, listings.window, wait
                    );
                    if super::copy_stop::stopped_during(wait).await {
                        return Err(ProviderError::Cancelled);
                    }
                    continue;
                }
            }
            let response =
                send_with_retry_replayable(&self.client, || build(auth.clone()), &single_attempt)
                    .await
                    .map_http_err(|e| {
                        ProviderError::ConnectionFailed(e.without_url().to_string())
                    })?;
            let status = response.status();
            let sent_again = status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || (resend == Resend::RefusedOrFailed && is_server_failure(status));
            if retries >= config.max_retries || !sent_again {
                return Ok(response);
            }
            let retry_after = zoho_retry_after(&response);
            let wait = zoho_retry_wait(status, retry_after, retries, &config);
            info!(
                "Zoho WorkDrive answered {} to {} (Retry-After {:?}); retry {}/{} in {:?}",
                status,
                response.url().path(),
                response.headers().get(reqwest::header::RETRY_AFTER),
                retries + 1,
                config.max_retries,
                wait
            );
            retries += 1;
            // Release the connection before a wait that can last minutes.
            drop(response);
            if super::copy_stop::stopped_during(wait).await {
                return Err(ProviderError::Cancelled);
            }
        }
    }

    /// Move the item `id` to the trash: a PATCH of its status to "51" (Zoho
    /// JSON:API convention). An item that is gone already is no error.
    async fn trash_by_id(&self, id: &str) -> Result<(), ProviderError> {
        let url = format!("{}/files/{}", self.api_base(), id);
        let body = serde_json::json!({
            "data": {
                "attributes": {
                    "status": "51"
                },
                "type": "files"
            }
        });

        info!("Zoho WorkDrive move to trash: PATCH {} id={}", url, id);
        let payload = body.to_string();
        let resp = self
            .send_api(None, Resend::RefusedOrFailed, |auth| {
                self.client
                    .patch(&url)
                    .header(AUTHORIZATION, auth)
                    .header(
                        CONTENT_TYPE,
                        HeaderValue::from_static("application/vnd.api+json"),
                    )
                    .body(payload.clone())
            })
            .await?;

        if !resp.status().is_success() && resp.status().as_u16() != 404 {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            let outcome = if is_server_failure(status) {
                "Delete not confirmed, the item may be in the trash already"
            } else {
                "Delete failed"
            };
            return Err(ProviderError::Other(format!(
                "{outcome} ({status}): {}",
                sanitize_api_error(&text)
            )));
        }
        Ok(())
    }

    /// Check that the folder just created in `parent_id` has the name asked
    /// for. Beside `Docs`, Zoho answers a create of `docs` with a folder named
    /// `docs <date and time>`: under that name nothing finds it again, so it
    /// is moved to the trash, by its id and only if it lists empty, and the
    /// create fails (what is added to it after that listing goes to the trash
    /// with it, where it can be restored). An answer without the name is settled by the parent's
    /// listing. Only a folder that the parent lists now and did not list
    /// `before` the create is this create's own, and nothing else is removed.
    async fn confirm_created_name(
        &self,
        path: &str,
        wanted: &str,
        parent_id: &str,
        before: &[String],
        answer: &str,
    ) -> Result<(), ProviderError> {
        let id = answered_item_id(answer);
        let id = id.as_deref();
        let answer: serde_json::Value = serde_json::from_str(answer).unwrap_or_default();
        let mut stored = answer["data"]["attributes"]["name"]
            .as_str()
            .map(str::to_string);
        if stored.as_deref() == Some(wanted) {
            return Ok(());
        }
        let siblings = self.list_folder(parent_id).await;
        if stored.is_none() {
            let siblings = siblings.as_ref().map_err(|e| {
                ProviderError::ServerError(format!(
                    "Zoho WorkDrive made the folder {path} without stating its name, and the \
                     check of it failed: {e}"
                ))
            })?;
            stored = siblings
                .iter()
                .find(|entry| match id {
                    Some(id) => entry.id == id,
                    None => entry.is_folder() && entry.attributes.name == wanted,
                })
                .map(|entry| entry.attributes.name.clone());
            if stored.as_deref() == Some(wanted) {
                return Ok(());
            }
        }
        let Some(stored) = stored else {
            return Err(ProviderError::ServerError(format!(
                "Zoho WorkDrive accepted the create of the folder {path}, but does not list it"
            )));
        };
        if id.is_some_and(|id| before.iter().any(|known| known == id)) {
            return Err(ProviderError::ServerError(format!(
                "Zoho WorkDrive answered the create of the folder {path} with '{stored}', which \
                 was there already. Nothing was removed."
            )));
        }
        let siblings = siblings.unwrap_or_default();
        let made = id.filter(|id| {
            siblings
                .iter()
                .any(|entry| entry.id == *id && entry.is_folder())
        });
        let content = match made {
            Some(id) => self.list_folder(id).await.ok().map(|content| (id, content)),
            None => None,
        };
        let outcome = match content {
            Some((id, content)) if content.is_empty() => match self.trash_by_id(id).await {
                Ok(()) => "That folder was moved to the trash.".to_string(),
                // The answer can be lost after the move was made.
                Err(e) => format!(
                    "Whether that folder was moved to the trash is not known ({e}): look for it in \
                     the parent folder and in the trash."
                ),
            },
            Some(_) => "That folder is not empty and was not removed.".to_string(),
            None => "That folder was not removed.".to_string(),
        };
        let twin = siblings
            .into_iter()
            .filter(|entry| Some(entry.id.as_str()) != id)
            .map(|entry| entry.attributes.name)
            .find(|name| name.to_lowercase() == wanted.to_lowercase());
        Err(ProviderError::InvalidPath(format!(
            "{} {}",
            match twin {
                Some(twin) => format!(
                    "Zoho WorkDrive takes '{wanted}' and '{twin}', which is there already, as the \
                     same name: it made the folder {path} as '{stored}'."
                ),
                None => format!("Zoho WorkDrive made the folder {path} as '{stored}'."),
            },
            outcome
        )))
    }

    /// List files in a folder by ID.
    /// - Privatespace root: GET /privatespace/{id}/files
    /// - All other folders:  GET /files/{id}/files (universal endpoint)
    async fn list_folder(&self, folder_id: &str) -> Result<Vec<FileResource>, ProviderError> {
        let mut all_files = Vec::new();
        let mut cursor = "0".to_string();
        // A page that names an earlier one as the next would list forever.
        let mut sent = std::collections::HashSet::new();

        // Privatespace root needs its own endpoint; everything else uses /files/{id}/files
        let collection = if self.privatespace_id.as_deref() == Some(folder_id) {
            "privatespace"
        } else {
            "files"
        };

        loop {
            sent.insert(cursor.clone());
            let url = format!(
                "{}/{}/{}/files?page%5Blimit%5D={}&page%5Bnext%5D={}",
                self.api_base(),
                collection,
                folder_id,
                LIST_PAGE_LIMIT,
                urlencoding::encode(&cursor)
            );
            let page = self.list_page(&url, folder_id).await?;
            let count = page.data.len();
            info!("Zoho WorkDrive list parsed {} items", count);
            debug!(
                "Zoho WorkDrive list page cursor (folder_id={}): has_next {:?}",
                folder_id,
                page.links
                    .as_ref()
                    .and_then(|links| links.cursor.as_ref())
                    .map(|cursor| cursor.has_next)
            );
            all_files.extend(page.data);
            match next_page_cursor(page.links.as_ref(), count) {
                Ok(Some(next)) if sent.contains(&next) => {
                    return Err(ProviderError::Other(format!(
                        "List files error (folder_id={folder_id}): a page named one already listed as the next"
                    )))
                }
                Ok(Some(next)) => cursor = next,
                Ok(None) => break,
                Err(why) => {
                    return Err(ProviderError::Other(format!(
                        "List files error (folder_id={folder_id}): {why}"
                    )))
                }
            }
        }

        Ok(all_files)
    }

    /// One page of a folder listing. A body that breaks off or comes empty
    /// under a success status is asked for once more, then is an error that
    /// says so: read as empty text it failed as `Parse files error: EOF while
    /// parsing a value at line 1 column 0`, naming neither cause.
    async fn list_page(&self, url: &str, folder_id: &str) -> Result<FolderPage, ProviderError> {
        let mut asked_again = false;
        loop {
            let resp = self
                .send_api(Some(folder_id), Resend::RefusedOrFailed, |auth| {
                    self.client.get(url).header(AUTHORIZATION, auth)
                })
                .await?;

            let status = resp.status();
            // Logged once answered: the turn of a folder can wait a minute.
            info!("Zoho WorkDrive list: GET {} answered {}", url, status);
            let body = resp.text().await;

            if !status.is_success() {
                let body_text = body.unwrap_or_default();
                debug!(
                    "Zoho WorkDrive list error ({}): {}",
                    status,
                    log_preview(&body_text, 300)
                );
                return Err(list_folder_failure(status, folder_id, &body_text));
            }

            let body_text = match body {
                Ok(text) if !text.trim().is_empty() => text,
                unread if !asked_again => {
                    info!(
                        "Zoho WorkDrive list (folder_id={}): {}, asking again",
                        folder_id,
                        unread.err().map_or("empty body".to_string(), |e| e.without_url().to_string())
                    );
                    asked_again = true;
                    continue;
                }
                Ok(_) => {
                    return Err(ProviderError::NetworkError(format!(
                        "List files error (folder_id={folder_id}): WorkDrive answered {status} with an empty body, twice"
                    )))
                }
                Err(e) => {
                    return Err(ProviderError::NetworkError(format!(
                        "List files error (folder_id={folder_id}): the answer broke off before its body was read, twice: {}", e.without_url()
                    )))
                }
            };

            debug!(
                "Zoho WorkDrive list response ({} bytes): {}",
                body_text.len(),
                log_preview(&body_text, 500)
            );

            return serde_json::from_str(&body_text).map_err(|e| {
                ProviderError::Other(format!(
                    "Parse files error: {} (an answer of {} bytes, not shown)",
                    super::json_parse_error(&e),
                    body_text.len()
                ))
            });
        }
    }

    /// Convert a FileResource to RemoteEntry
    fn to_remote_entry(&self, file: &FileResource, parent_path: &str) -> RemoteEntry {
        let is_dir = file.is_folder();
        let size = file
            .attributes
            .storage_info
            .as_ref()
            .and_then(|s| s.size_in_bytes)
            .unwrap_or(0);

        let path = if parent_path == "/" {
            format!("/{}", file.attributes.name)
        } else {
            format!(
                "{}/{}",
                parent_path.trim_end_matches('/'),
                file.attributes.name
            )
        };

        let mut metadata = HashMap::new();
        metadata.insert("id".to_string(), file.id.clone());

        // Include labels in metadata if present (serialized as JSON array of {name, color})
        if let Some(labels) = &file.attributes.labels {
            if !labels.is_empty() {
                let label_data: Vec<serde_json::Value> = labels
                    .iter()
                    .filter_map(|lv| {
                        // Labels can be full objects or just ID strings
                        if let Some(obj) = lv.as_object() {
                            let attrs = obj.get("attributes").and_then(|a| a.as_object());
                            let name = attrs
                                .and_then(|a| a.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let color = attrs
                                .and_then(|a| a.get("color"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !name.is_empty() {
                                Some(serde_json::json!({"name": name, "color": color}))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .collect();
                if !label_data.is_empty() {
                    metadata.insert(
                        "zoho_labels".to_string(),
                        serde_json::to_string(&label_data).unwrap_or_default(),
                    );
                }
            }
        }

        // Store file_type and extn for debugging / native doc detection
        if !file.attributes.file_type.is_empty() {
            metadata.insert("file_type".to_string(), file.attributes.file_type.clone());
        }
        if let Some(ref extn) = file.attributes.extn {
            metadata.insert("extn".to_string(), extn.clone());
        }

        // Detect Zoho native documents by extn OR file_type
        let native_export = file
            .attributes
            .extn
            .as_deref()
            .and_then(zoho_native_export_info)
            .or_else(|| zoho_native_export_info(&file.attributes.file_type));
        if let Some((_, format, office_ext)) = native_export {
            metadata.insert("isZohoNativeDoc".to_string(), "true".to_string());
            metadata.insert("exportFormat".to_string(), format.to_string());
            metadata.insert("exportExtension".to_string(), office_ext.to_string());
        }

        RemoteEntry {
            name: file.attributes.name.clone(),
            path,
            is_dir,
            size,
            modified: file
                .attributes
                .modified_time_i18
                .clone()
                .or_else(|| file.attributes.modified_time.clone()),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata,
        }
    }

    /// List root directory: team folders (as directories) + privatespace files
    async fn list_root(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        // Without the team folders the root listing is not the root: a
        // caller would read every team folder as gone. A discovery that
        // failed before is tried again first, so a refresh recovers.
        if !self.reread_team_folders_if_unread().await {
            return Err(ProviderError::ServerError(
                "The team folders could not be read, so the root listing would be incomplete: \
                 try again"
                    .into(),
            ));
        }
        let mut entries = Vec::new();

        // 1. Team folders as virtual directory entries
        for (id, name) in &self.team_folders {
            let mut metadata = HashMap::new();
            metadata.insert("id".to_string(), id.clone());
            metadata.insert("resource_type".to_string(), "teamfolder".to_string());
            entries.push(RemoteEntry {
                name: name.clone(),
                path: format!("/{}", name),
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

        // 2. Privatespace files (My Folders contents): merge at root level
        if let Some(ref ps_id) = self.privatespace_id {
            match self.list_folder(ps_id).await {
                Ok(files) => {
                    for f in &files {
                        entries.push(self.to_remote_entry(f, "/"));
                    }
                    info!(
                        "Zoho WorkDrive root: {} team folders + {} privatespace items",
                        self.team_folders.len(),
                        files.len()
                    );
                }
                Err(e) => {
                    info!("Zoho WorkDrive privatespace list error: {}", e);
                    // Cached team folders do not make a failed privatespace
                    // listing complete. A missing private file is unverified.
                    return Err(e);
                }
            }
        } else {
            info!("Zoho WorkDrive: no privatespace_id set");
        }

        if entries.is_empty() {
            info!(
                "Zoho WorkDrive root listing is empty: no team folders and no privatespace files"
            );
        }

        Ok(entries)
    }

    /// Find a file/folder by name in a parent folder
    async fn find_by_name(
        &self,
        name: &str,
        parent_id: &str,
    ) -> Result<Option<FileResource>, ProviderError> {
        let files = self.list_folder(parent_id).await?;
        Ok(files.into_iter().find(|f| f.attributes.name == name))
    }

    /// Refuse to undo a first step onto `name` in the folder `parent_id`
    /// when an item other than `file_id` took that name since: what
    /// WorkDrive does with a taken name is not documented. `path` names the
    /// way back in the error.
    async fn way_back_is_free(
        &self,
        name: &str,
        parent_id: &str,
        file_id: &str,
        path: &str,
    ) -> Result<(), ProviderError> {
        match self.find_by_name(name, parent_id).await? {
            Some(found) if found.id != file_id => Err(ProviderError::AlreadyExists(format!(
                "{path} was taken by another item, so the first step was not undone"
            ))),
            _ => Ok(()),
        }
    }

    /// Move the item `file_id` into the folder `to_parent_id` under its name.
    async fn move_file_into(
        &self,
        file_id: &str,
        to_parent_id: &str,
        to: &str,
    ) -> Result<(), ProviderError> {
        let move_body = move_request_body(file_id, to_parent_id);
        let url = format!("{}/files", self.api_base());
        let payload = move_body.to_string();
        let resp = self
            .send_api(None, Resend::RefusedOrFailed, |auth| {
                self.client
                    .patch(&url)
                    .header(AUTHORIZATION, auth)
                    .header(
                        CONTENT_TYPE,
                        HeaderValue::from_static("application/vnd.api+json"),
                    )
                    .body(payload.clone())
            })
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::CONFLICT {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            return Err(ProviderError::Other(format!(
                "Move failed ({}): {}",
                status,
                sanitize_api_error(&text)
            )));
        }
        Ok(())
    }

    /// Rename the item `file_id` to `new_name` in the folder it is in.
    async fn rename_file_in_place(
        &self,
        file_id: &str,
        new_name: &str,
        to: &str,
    ) -> Result<(), ProviderError> {
        let rename_body = serde_json::json!({
            "data": {
                "attributes": {
                    "name": new_name
                },
                "type": "files"
            }
        });
        let url = format!("{}/files/{}", self.api_base(), file_id);
        let payload = rename_body.to_string();
        let resp = self
            .send_api(None, Resend::RefusedOrFailed, |auth| {
                self.client
                    .patch(&url)
                    .header(AUTHORIZATION, auth)
                    .header(
                        CONTENT_TYPE,
                        HeaderValue::from_static("application/vnd.api+json"),
                    )
                    .body(payload.clone())
            })
            .await?;
        if !resp.status().is_success() {
            if resp.status() == reqwest::StatusCode::CONFLICT {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            return Err(ProviderError::Other(format!(
                "Rename failed: {}",
                resp.status()
            )));
        }
        Ok(())
    }

    /// Move `from` into the folder of `to` and/or rename it: two calls when
    /// both change. The folder cache is `rename`'s to clean up.
    async fn move_then_rename(&mut self, from: &str, to: &str) -> Result<String, ProviderError> {
        let from_path_is_absolute = from.starts_with('/');
        let from_path = from.trim_matches('/');
        let (from_parent_path, file_name) = if let Some(pos) = from_path.rfind('/') {
            (&from_path[..pos], &from_path[pos + 1..])
        } else {
            ("", from_path)
        };

        let (from_parent_id, found) = self
            .find_in_parent(from_path_is_absolute, from_parent_path, file_name)
            .await?;

        let file = found.ok_or_else(|| ProviderError::NotFound(from.to_string()))?;

        let to_path_is_absolute = to.starts_with('/');
        let to_path = to.trim_matches('/');
        let (to_parent_path, new_name) = if let Some(pos) = to_path.rfind('/') {
            (&to_path[..pos], &to_path[pos + 1..])
        } else {
            ("", to_path)
        };

        let to_parent = self
            .parent_folder_with_listing(to_path_is_absolute, to_parent_path)
            .await?;
        let to_parent_id = to_parent.id;

        let is_cross_folder = from_parent_id != to_parent_id;
        let is_rename = file_name != new_name;

        // The move keeps the old name. When the destination folder already
        // holds it, the rename goes first, in the source folder, so neither
        // step puts two items under one name; when the source folder also
        // holds the new name, either order would, and nothing is changed.
        let rename_first = is_cross_folder
            && is_rename
            && match to_parent.listing {
                Some(files) => files.iter().any(|f| f.attributes.name == file_name),
                None => self.find_by_name(file_name, &to_parent_id).await?.is_some(),
            };
        if rename_first
            && self
                .find_by_name(new_name, &from_parent_id)
                .await?
                .is_some()
        {
            return Err(ProviderError::Other(format!(
                "Cannot move {from} to {to} in two steps without two items sharing a name: \
                 the destination folder holds {file_name} and the source folder holds {new_name}"
            )));
        }
        // Two steps when both the folder and the name change. If the second
        // fails, the first is undone, and if that fails too the error says
        // where the item is.
        let at = |absolute: bool, parent: &str, name: &str| {
            let slash = if absolute { "/" } else { "" };
            if parent.is_empty() {
                format!("{slash}{name}")
            } else {
                format!("{slash}{parent}/{name}")
            }
        };
        if !is_cross_folder {
            if is_rename {
                self.rename_file_in_place(&file.id, new_name, to).await?;
            }
        } else if rename_first {
            self.rename_file_in_place(&file.id, new_name, to).await?;
            if let Err(e) = self.move_file_into(&file.id, &to_parent_id, to).await {
                let undone = match self
                    .way_back_is_free(file_name, &from_parent_id, &file.id, from)
                    .await
                {
                    Ok(()) => self.rename_file_in_place(&file.id, file_name, from).await,
                    Err(e) => Err(e),
                };
                let now_at = at(from_path_is_absolute, from_parent_path, new_name);
                return Err(super::second_step_failed(from, to, &now_at, e, undone));
            }
        } else {
            self.move_file_into(&file.id, &to_parent_id, to).await?;
            info!("Moved {} to folder {}", from, to_parent_path);
            if is_rename {
                if let Err(e) = self.rename_file_in_place(&file.id, new_name, to).await {
                    let undone = match self
                        .way_back_is_free(file_name, &from_parent_id, &file.id, from)
                        .await
                    {
                        Ok(()) => self.move_file_into(&file.id, &from_parent_id, from).await,
                        Err(e) => Err(e),
                    };
                    let now_at = at(to_path_is_absolute, to_parent_path, file_name);
                    return Err(super::second_step_failed(from, to, &now_at, e, undone));
                }
            }
        }

        info!("Renamed {} to {}", from, to);
        Ok(file.id)
    }

    /// Take a successfully deleted team folder off the live root.
    fn retire_discovered_team_folder(&mut self, id: &str) {
        let Some(index) = self
            .team_folders
            .iter()
            .position(|(folder_id, _)| folder_id == id)
        else {
            return;
        };
        let entry = self.team_folders.remove(index);
        if !self
            .trashed_team_folders
            .iter()
            .any(|(folder_id, _)| folder_id == &entry.0)
        {
            self.trashed_team_folders.push(entry);
        }
    }

    /// Drop the cached ids of the folder at `path` (absolute, or relative to
    /// the current folder) and of every folder under it. A rename, move or
    /// delete leaves them pointing at a folder that is no longer there: after
    /// `/a` moved to `/b`, a new `/a` still resolved to the moved folder, and
    /// deleting `/a/x` deleted `/b/x`.
    fn forget_folder(&mut self, path: &str) {
        let trimmed = path.trim_matches('/');
        let path = if path.starts_with('/') {
            format!("/{trimmed}")
        } else {
            format!("{}/{trimmed}", self.current_path.trim_end_matches('/'))
        };
        let below = format!("{}/", path.trim_end_matches('/'));
        self.folder_cache
            .retain(|cached, _| *cached != path && !cached.starts_with(&below));
    }

    /// The key [`Self::resolve_path`] caches `path` under: absolute, one slash
    /// between names. A relative path is read from the current folder.
    fn cache_key(&self, path: &str) -> String {
        let absolute = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{path}", self.current_path)
        };
        let names: Vec<&str> = absolute.split('/').filter(|s| !s.is_empty()).collect();
        format!("/{}", names.join("/"))
    }

    /// Cache the ids of the folders the listing of `folder` (a
    /// [`Self::cache_key`]) shows, so listing one of them next does not list
    /// `folder` again to find it. A tree walk listed each folder once more
    /// per subfolder, and WorkDrive refuses the 20th listing of one folder
    /// within a minute. The listing is what `folder` holds now: a child cached
    /// under a name it shows for no folder, or for another folder, is
    /// forgotten with what was cached below it. A name shown twice is left to
    /// [`Self::resolve_path`], which takes the first.
    fn remember_listed_folders(&mut self, folder: &str, entries: &[RemoteEntry]) {
        let prefix = if folder == "/" {
            "/".to_string()
        } else {
            format!("{folder}/")
        };
        let mut shown: HashMap<&str, usize> = HashMap::new();
        for entry in entries {
            *shown.entry(entry.name.as_str()).or_default() += 1;
        }
        let listed: HashMap<String, String> = entries
            .iter()
            .filter(|e| e.is_dir && shown[e.name.as_str()] == 1)
            .filter(|e| !e.name.is_empty() && !e.name.contains('/'))
            .filter_map(|e| Some((format!("{prefix}{}", e.name), e.metadata.get("id")?.clone())))
            .collect();
        let stale: Vec<String> = self
            .folder_cache
            .iter()
            .filter(|(path, id)| {
                path.strip_prefix(prefix.as_str())
                    .is_some_and(|name| !name.is_empty() && !name.contains('/'))
                    && listed.get(path.as_str()) != Some(*id)
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in stale {
            self.forget_folder(&path);
        }
        self.folder_cache.extend(listed);
    }

    /// The id of `parent`, the folder part of a path already stripped of
    /// its slashes. An absolute path resolves from the root (the cached
    /// `/`) and a relative one from the current folder, as on every other
    /// provider. Until 2026-09-25 a one-segment path went to the current
    /// folder even with a leading slash, and a longer relative path went to
    /// the root.
    async fn parent_folder_id(
        &mut self,
        absolute: bool,
        parent: &str,
    ) -> Result<String, ProviderError> {
        if absolute {
            self.resolve_path(parent).await
        } else {
            self.parent_folder_with_listing(false, parent)
                .await
                .map(|r| r.id)
        }
    }

    async fn parent_folder_with_listing(
        &mut self,
        absolute: bool,
        parent: &str,
    ) -> Result<FolderResolution, ProviderError> {
        if absolute {
            return self.resolve_path_with_listing(parent).await;
        }
        if parent.is_empty() {
            if self.current_is_legacy_alias {
                let path = self.current_path.clone();
                return self.resolve_path_with_listing(&path).await;
            }
            return Ok(FolderResolution {
                id: self.current_folder_id.clone(),
                listing: None,
                alias_derived: false,
            });
        }
        let joined = format!("{}/{parent}", self.current_path.trim_end_matches('/'));
        self.resolve_path_with_listing(&joined).await
    }

    /// A parent's access/name probe can also answer the immediate child lookup.
    async fn find_in_parent(
        &mut self,
        absolute: bool,
        parent: &str,
        name: &str,
    ) -> Result<(String, Option<FileResource>), ProviderError> {
        let (parent_id, entry, _) = self.find_among_siblings(absolute, parent, name).await?;
        Ok((parent_id, entry))
    }

    /// [`Self::find_in_parent`], and the ids of everything in the parent when
    /// its listing was what answered.
    async fn find_among_siblings(
        &mut self,
        absolute: bool,
        parent: &str,
        name: &str,
    ) -> Result<(String, Option<FileResource>, Vec<String>), ProviderError> {
        let at_root = parent.is_empty() && (absolute || self.current_path == "/");
        let resolved = self.parent_folder_with_listing(absolute, parent).await?;
        if at_root {
            // Match the root namespace used by stat/list/navigation: team
            // names win over private-space children. Team-only accounts also
            // accept a discovered ID, never an unknown child of the team ID.
            let team = match self.confirmed_team_folder(name).await? {
                Some(id) => Some(id),
                None => self
                    .privatespace_id
                    .is_none()
                    .then(|| self.team_folders.iter().find(|(id, _)| id == name))
                    .flatten()
                    .map(|(id, _)| id.clone()),
            };
            if let Some(id) = team {
                self.list_folder(&id).await?;
                let found = FileResource::discovered_folder(id, name);
                return Ok((resolved.id, Some(found), Vec::new()));
            }
            if self.privatespace_id.is_none() {
                return Err(ProviderError::NotFound(format!("/{name}")));
            }
        }
        let siblings = match resolved.listing {
            Some(files) => files,
            None => self.list_folder(&resolved.id).await?,
        };
        let ids = siblings.iter().map(|f| f.id.clone()).collect();
        let entry = siblings.into_iter().find(|f| f.attributes.name == name);
        Ok((resolved.id, entry, ids))
    }

    /// Accept only root identifiers returned by this account's discovery.
    fn is_discovered_root_id(&self, id: &str) -> bool {
        self.privatespace_id.as_deref() == Some(id)
            || self.team_folders.iter().any(|(root, _)| root == id)
    }

    /// Resolve names first, with discovered root IDs as a legacy-profile fallback.
    async fn resolve_path(&mut self, path: &str) -> Result<String, ProviderError> {
        self.resolve_path_with_listing(path).await.map(|r| r.id)
    }

    /// Return an already fetched target listing only to this operation, never
    /// cache it: a later call must recheck access and name/alias precedence.
    ///
    /// A cached id is used only once WorkDrive confirmed it
    /// ([`Self::confirmed_cached_folder`]): another client may have moved a
    /// cached folder away and made a new one under its name, and an
    /// operation under the path would then act inside the moved one.
    /// Otherwise every name is looked up in the folder the server just
    /// returned.
    async fn resolve_path_with_listing(
        &mut self,
        path: &str,
    ) -> Result<FolderResolution, ProviderError> {
        self.require_root()?;
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Ok(FolderResolution {
                id: self
                    .folder_cache
                    .get("/")
                    .cloned()
                    .unwrap_or_else(|| self.current_folder_id.clone()),
                listing: None,
                alias_derived: false,
            });
        }

        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let team = self.confirmed_team_folder(parts[0]).await?;
        let was_cached = self
            .folder_cache
            .contains_key(&format!("/{}", parts.join("/")));
        if let Some(id) = self
            .confirmed_cached_folder(&parts, team.as_deref())
            .await?
        {
            return Ok(FolderResolution {
                id,
                listing: None,
                alias_derived: false,
            });
        }
        // The team folder was confirmed before the cached ids were read, and
        // can have been renamed while they were: when they were read and not
        // confirmed, it is confirmed again before the walk starts in it.
        let team = match team {
            Some(_) if was_cached => self.confirmed_team_folder(parts[0]).await?,
            team => team,
        };
        // First component: check team folders by name, then privatespace contents
        let first = parts[0];
        let mut current_path = format!("/{}", first);

        let mut legacy_root = false;
        let mut target_listing = None;
        let mut current_id = if let Some(id) = team {
            self.folder_cache.insert(current_path.clone(), id.clone());
            id
        } else {
            // Try privatespace listing
            // Older rclone imports saved their workspace/privatespace id as
            // the start path. Accept only roots this account's discovery
            // actually returned, after giving a real folder name precedence.
            // Never treat an arbitrary opaque-looking path as an API id.
            let id = if self.privatespace_id.is_none() && self.is_discovered_root_id(first) {
                // A team-only account has a synthetic root of discovered team
                // folders, not a listable /files/{team_id}/files directory.
                // Discovery may outlive access: do not move cwd into a root
                // whose listing is now refused.
                target_listing = Some(self.list_folder(first).await?);
                legacy_root = true;
                first.to_string()
            } else {
                // A team-only root contains only discovered team folders.
                // The current folder is never a substitute for that root.
                let Some(root_id) = self.privatespace_id.as_deref() else {
                    return Err(ProviderError::NotFound(current_path.clone()));
                };
                let root_files = self.list_folder(root_id).await?;
                match root_files.iter().find(|file| file.attributes.name == first) {
                    Some(file) => file.id.clone(),
                    None if self.is_discovered_root_id(first) => {
                        target_listing = Some(if root_id == first {
                            root_files
                        } else {
                            self.list_folder(first).await?
                        });
                        legacy_root = true;
                        first.to_string()
                    }
                    None => return Err(ProviderError::NotFound(current_path.clone())),
                }
            };
            // An alias is valid only while no real child has this name.
            // Caching it (or descendants) would hide a child created later.
            if !legacy_root {
                self.folder_cache.insert(current_path.clone(), id.clone());
            }
            id
        };

        // Remaining components: normal walk via /files/{id}/files listing
        for part in &parts[1..] {
            current_path = format!("{}/{}", current_path, part);

            // The probe lists current_id, so consume it for this first child.
            // It must not be returned as a listing of the resolved child.
            let found = match target_listing.take() {
                Some(files) => files.into_iter().find(|f| f.attributes.name == *part),
                None => self.find_by_name(part, &current_id).await?,
            };
            let file = found.ok_or_else(|| ProviderError::NotFound(current_path.clone()))?;

            current_id = file.id.clone();
            if !legacy_root {
                self.folder_cache.insert(current_path.clone(), file.id);
            }
        }

        Ok(FolderResolution {
            id: current_id,
            listing: target_listing,
            alias_derived: legacy_root,
        })
    }

    /// The id of the team folder named `name`, read back by id first
    /// (`GET /files/{id}`: its name and an active status): another client may
    /// have renamed the folder discovery found under this name, and made a
    /// new one with it. On a mismatch the team folders are discovered again
    /// and the new id read back the same way; a name that discovery no
    /// longer returns refuses the operation that found it gone (the next
    /// one reads it as no team folder, `None`), and one that cannot be
    /// confirmed refuses the operation instead of acting in another folder.
    async fn confirmed_team_folder(&mut self, name: &str) -> Result<Option<String>, ProviderError> {
        let named = |p: &Self| {
            p.team_folders
                .iter()
                .find(|(_, folder)| folder == name)
                .map(|(id, _)| id.clone())
        };
        let unconfirmed = || {
            ProviderError::ServerError(format!(
                "The team folder /{name} could not be confirmed (renamed or replaced since it \
                 was found), so nothing was done in it: try again"
            ))
        };
        // A workspaces mapping in doubt names nothing for sure: a name it has
        // may be a team folder of the same name, read again below.
        let mapped = named(self);
        let Some(id) = mapped.clone().filter(|_| !self.kept_workspaces_in_doubt()) else {
            if !self.team_folders_unknown() {
                return Ok(None);
            }
            // The team folders were never read whole: /{name} may be one.
            // Read them again, and refuse while they stay unread.
            let unread = || {
                ProviderError::ServerError(format!(
                    "The team folders could not be read, so /{name} could not be told apart \
                     from a team folder: nothing was done, try again"
                ))
            };
            if !self.reread_team_folders_if_unread().await {
                return Err(unread());
            }
            return match named(self) {
                // A name the mapping in doubt had, gone from the one read
                // since: the operation meant for it is refused, never carried
                // into a private folder of the name.
                None if mapped.is_some() => Err(unconfirmed()),
                None => Ok(None),
                Some(fresh) if self.team_folder_is(&fresh, name).await? => Ok(Some(fresh)),
                Some(_) => Err(unconfirmed()),
            };
        };
        if self.team_folder_is(&id, name).await? {
            return Ok(Some(id));
        }
        let Some(team) = self.team_id.clone() else {
            return Err(unconfirmed());
        };
        // Read the mapping again without touching the one kept: dropped
        // half way, the refresh leaves it whole. A mapping read from the
        // other listing (team folders or workspaces) or empty is no answer
        // about this one.
        let Ok(Some(listing)) = self.fetch_team_folders(&team).await else {
            return Err(unconfirmed());
        };
        // The same rule as a root refresh: the workspaces replace team
        // folders only when the same read found the team folders listing
        // whole and empty.
        if !self.answers_for_the_team_folders(&listing) {
            return Err(unconfirmed());
        }
        self.keep_team_folders(listing.source, listing.found);
        // The fresh mapping is kept, empty or not. The operation meant for
        // the folder no longer of this name is refused, never carried into
        // a private folder of it; the next one acts on the mapping kept.
        match named(self) {
            Some(fresh) if self.team_folder_is(&fresh, name).await? => Ok(Some(fresh)),
            _ => Err(unconfirmed()),
        }
    }

    /// Whether WorkDrive reads the folder `id` as the active folder `name`.
    async fn team_folder_is(&self, id: &str, name: &str) -> Result<bool, ProviderError> {
        let url = format!("{}/files/{}", self.api_base(), id);
        let resp = self
            .send_api(None, Resend::RefusedOrFailed, |auth| {
                self.client.get(&url).header(AUTHORIZATION, auth)
            })
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "Zoho WorkDrive team folder lookup failed: HTTP {status}"
            )));
        }
        let text = super::version_listing_text(resp).await?;
        let Ok(detail) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Ok(false);
        };
        let attributes = &detail["data"]["attributes"];
        let active = match &attributes["status"] {
            serde_json::Value::Number(n) => n.as_u64() == Some(1),
            serde_json::Value::String(s) => s == "1",
            _ => false,
        };
        Ok(active && attributes["name"].as_str() == Some(name))
    }

    /// The id cached for the folder at `parts`, once WorkDrive confirmed
    /// that it is still there: each folder on the way, from the top down,
    /// read back by id (`GET /files/{id}`), its name the one asked for and
    /// its parent the folder cached above it (the private space for the
    /// first, a team folder being found by its discovered name). Top down,
    /// so a parent confirmed after its child cannot stand in for a child
    /// moved meanwhile, and then the folders above the leaf again (a team
    /// folder by its name), so a parent moved or renamed after its own read
    /// is seen too. What remains is a folder moved after its own last read,
    /// while the reads after it run or before the request that uses them,
    /// which WorkDrive cannot close: its trash and move take no precondition
    /// on the parent, so this narrows that race and does not end it. One request
    /// a folder and no listing, so the listings of a folder keep their
    /// window for listings. `None` when a folder on the way is not cached;
    /// when one is not where the cache has it, the ids on the way are
    /// forgotten and `None` sends the caller to walk the path.
    async fn confirmed_cached_folder(
        &mut self,
        parts: &[&str],
        team: Option<&str>,
    ) -> Result<Option<String>, ProviderError> {
        #[derive(Deserialize)]
        struct Placed {
            name: String,
            #[serde(default)]
            parent_id: Option<String>,
            /// 1 active; a folder in the trash (51) or deleted (61) keeps
            /// its name and parent.
            #[serde(default)]
            status: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        struct Item {
            attributes: Placed,
        }
        #[derive(Deserialize)]
        struct Detail {
            data: Item,
        }
        let mut path = String::new();
        let mut ids = Vec::with_capacity(parts.len());
        for part in parts {
            path = format!("{path}/{part}");
            let Some(id) = self.folder_cache.get(&path) else {
                return Ok(None);
            };
            ids.push(id.clone());
        }
        // A team folder's own id is the one WorkDrive just confirmed
        // ([`Self::confirmed_team_folder`]).
        let (first, mut in_place) = match team {
            Some(team) => (1, team == ids[0]),
            None => (0, true),
        };
        let first = if in_place { first } else { ids.len() };
        // Top down to the leaf, then the folders above it once more: a
        // folder moved after its own read but before the leaf's still
        // names the same parent to the leaf, and only a read after the
        // leaf's shows the move.
        let reads = (first..ids.len()).chain(first..ids.len().saturating_sub(1));
        for at in reads {
            let above = if at == 0 {
                self.privatespace_id.clone()
            } else {
                Some(ids[at - 1].clone())
            };
            let url = format!("{}/files/{}", self.api_base(), ids[at]);
            let resp = self
                .send_api(None, Resend::RefusedOrFailed, |auth| {
                    self.client.get(&url).header(AUTHORIZATION, auth)
                })
                .await?;
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                in_place = false;
                break;
            }
            if !status.is_success() {
                return Err(ProviderError::ServerError(format!(
                    "Zoho WorkDrive folder lookup failed: HTTP {status}"
                )));
            }
            let text = super::version_listing_text(resp).await?;
            // An answer in another shape confirms nothing: the walk decides.
            let Ok(placed) = serde_json::from_str::<Detail>(&text).map(|d| d.data.attributes)
            else {
                in_place = false;
                break;
            };
            let active = match &placed.status {
                Some(serde_json::Value::Number(n)) => n.as_u64() == Some(1),
                Some(serde_json::Value::String(s)) => s == "1",
                _ => false,
            };
            if !active || placed.name != parts[at] || above.is_none() || placed.parent_id != above {
                in_place = false;
                break;
            }
        }
        // The team folder was confirmed before the folders below it: read
        // after the leaf, a rename meanwhile is seen as for any parent.
        if in_place && team.is_some() && ids.len() > 1 {
            in_place = self.team_folder_is(&ids[0], parts[0]).await?;
        }
        if in_place {
            return Ok(ids.pop());
        }
        super::forget_cached_ancestors(&mut self.folder_cache, &path);
        Ok(None)
    }

    /// Pin IDs only for one search after checking the alias's name precedence.
    /// Each folder is listed once; no alias path or descendant survives this
    /// operation in the name cache, even on error or future cancellation.
    async fn find_alias_walk(
        &self,
        root: &str,
        resolved: FolderResolution,
        pattern: &str,
        started: std::time::Instant,
    ) -> Result<Vec<RemoteEntry>, ProviderError> {
        let mut walk = crate::sync_core::FindWalk::new(root);
        let mut folders = vec![(root.to_string(), resolved.id, resolved.listing)];
        let mut results = Vec::new();
        let mut listed = 0;
        while let Some((folder, id, probe)) = folders.pop() {
            listed += 1;
            if listed > super::FIND_FOLDER_LIMIT {
                return Err(ProviderError::Other(format!(
                    "Search stopped after {} folders under {root}: search a smaller folder",
                    super::FIND_FOLDER_LIMIT
                )));
            }
            if started.elapsed() >= super::FIND_WALK_BUDGET {
                return Err(ProviderError::Other(format!(
                    "Search stopped after {} s under {root}: search a smaller folder",
                    super::FIND_WALK_BUDGET.as_secs()
                )));
            }
            let files = match probe {
                Some(files) => files,
                None => match self.list_folder(&id).await {
                    Ok(files) => files,
                    Err(error)
                        if folder == root || !super::listing_failure_is_the_folders(&error) =>
                    {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::warn!("find: skipping {folder:?}: {error}");
                        continue;
                    }
                },
            };
            let mut ids = HashMap::new();
            let entries = files
                .iter()
                .map(|file| {
                    let entry = self.to_remote_entry(file, &folder);
                    if entry.is_walkable_dir() {
                        ids.entry(entry.path.clone())
                            .or_insert_with(|| file.id.clone());
                    }
                    entry
                })
                .collect();
            let sorted = walk.sort(&folder, entries);
            for (path, step) in &sorted.refused {
                tracing::warn!(
                    "find: skipping {path:?}, named in {folder}: {}",
                    step.reason()
                );
            }
            for path in sorted.follow {
                let id = ids.remove(&path).ok_or_else(|| {
                    ProviderError::ParseError(format!("Search listing has no folder ID for {path}"))
                })?;
                folders.push((path, id, None));
            }
            for entry in sorted.entries {
                if super::matches_find_pattern(&entry.name, pattern) {
                    results.push(entry);
                    if results.len() >= super::FIND_RESULT_LIMIT {
                        return Ok(results);
                    }
                }
            }
        }
        Ok(results)
    }
}

impl ZohoWorkdriveProvider {
    fn resume_account(&self) -> Option<String> {
        self.sync_namespace_identity()
            .or_else(|| self.account_email.clone())
    }

    fn resume_account_for_team_user(&self) -> Option<String> {
        self.team_user_id.clone().or_else(|| self.resume_account())
    }
}

#[async_trait]
impl StorageProvider for ZohoWorkdriveProvider {
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        let auth = self
            .oauth_manager
            .sync_owner_identity(&self.oauth_config())?;
        serde_json::to_string(&(
            auth.as_str(),
            &self.config.region,
            &self.team_id,
            &self.privatespace_id,
        ))
        .map(|value| Some(zeroize::Zeroizing::new(value)))
        .map_err(|_| ProviderError::TargetChanged)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::ZohoWorkdrive
    }

    fn display_name(&self) -> String {
        "Zoho WorkDrive".to_string()
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        let account_id = self
            .account_id
            .as_deref()
            .filter(|account_id| !account_id.trim().is_empty())?;
        if !self.connected {
            return None;
        }
        if let Some(team_id) = self
            .team_id
            .as_deref()
            .filter(|team_id| !team_id.trim().is_empty())
        {
            Some(serde_json::json!(["zohoworkdrive", account_id, team_id]).to_string())
        } else {
            Some(serde_json::json!(["zohoworkdrive", "personal", account_id]).to_string())
        }
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        // A connect that fails half way keeps nothing of an earlier one: a
        // root or team kept from before is not this connection's. The team
        // folders trashed since (the live listing no longer names them, only
        // the trash listing scans them) come back once the same account and
        // team are found again, never for another team, and a failed connect
        // (or a disconnect) keeps them retired for the next one. Team folders
        // known before also keep a discovery that both listings refuse
        // unread: the refusals do not make them an empty team.
        self.retire_connection();
        if !self.is_authenticated() {
            return Err(ProviderError::AuthenticationFailed(
                "Not authenticated. Complete OAuth2 flow first.".to_string(),
            ));
        }
        // Discover team and privatespace
        if let Err(e) = self.discover_team().await {
            self.forget_connection();
            return Err(e);
        }
        if let Some(retired) = self.retired_connection.take() {
            if self.account_id.as_deref() == Some(retired.account_id.as_str())
                && self.team_id.as_deref() == Some(retired.team_id.as_str())
            {
                // Neither listing read, or only an empty workspaces listing in
                // place of a team folders listing not offered: the team
                // folders known before stay unread, not an empty team.
                let read_as_none = self.team_folders_source.is_none()
                    || (self.team_folders_source == Some(TeamFolderSource::Workspaces)
                        && self.team_folders.is_empty());
                if retired.had_team_folders {
                    self.team_folders_known_before = true;
                    if read_as_none {
                        self.team_folders_unread = true;
                    }
                }
                for entry in retired.trashed_team_folders {
                    let known = |(id, _): &(String, String)| id == &entry.0;
                    if !self.team_folders.iter().any(known)
                        && !self.trashed_team_folders.iter().any(known)
                    {
                        self.trashed_team_folders.push(entry);
                    }
                }
            }
        }

        self.connected = true;
        self.current_path = "/".to_string();
        self.current_is_legacy_alias = false;
        info!(
            "Connected to Zoho WorkDrive ({})",
            self.account_email.as_deref().unwrap_or("unknown")
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.retire_connection();
        info!("Disconnected from Zoho WorkDrive");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        self.require_root()?;
        // Determine effective path
        let effective_path = if path == "." || path.is_empty() {
            self.current_path.clone()
        } else if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path.trim_end_matches('/'), path)
        };

        // Root listing: team folders + privatespace files combined
        if effective_path == "/" {
            let entries = self.list_root().await?;
            self.remember_listed_folders("/", &entries);
            return Ok(entries);
        }

        let is_current = path == "." || path.is_empty();
        let resolved = if is_current && !self.current_is_legacy_alias {
            FolderResolution {
                id: self.current_folder_id.clone(),
                listing: None,
                alias_derived: false,
            }
        } else {
            self.resolve_path_with_listing(&effective_path).await?
        };
        let files = match resolved.listing {
            Some(files) => files,
            None => self.list_folder(&resolved.id).await?,
        };
        if is_current && self.current_is_legacy_alias {
            self.current_folder_id = resolved.id.clone();
            self.current_is_legacy_alias = resolved.alias_derived;
        }
        let folder_id = resolved.id;

        let entries: Vec<RemoteEntry> = files
            .iter()
            .map(|f| self.to_remote_entry(f, &effective_path))
            .collect();
        let listed = self.cache_key(&effective_path);
        // resolve_path caches normal names, but deliberately leaves aliases
        // uncached. Their children must remain uncached too, including a
        // listing of "." after cd into a legacy root.
        if self.folder_cache.get(&listed) == Some(&folder_id) {
            self.remember_listed_folders(&listed, &entries);
        }
        Ok(entries)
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

        let resolved = self.resolve_path_with_listing(&new_path).await?;
        if new_path.trim_matches('/').is_empty() {
            // Team-only accounts have a synthetic root, not a listable team ID.
            self.list_root().await?;
        } else if resolved.listing.is_none() {
            self.list_folder(&resolved.id).await?;
        }
        self.current_folder_id = resolved.id;
        self.current_is_legacy_alias = resolved.alias_derived;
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
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let path_is_absolute = remote_path.starts_with('/');
        let path = remote_path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let (_parent_id, found) = self
            .find_in_parent(path_is_absolute, parent_path, file_name)
            .await?;

        let file = found.ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;

        // WorkDrive download URL (same for regular files and native docs: auto-converts)
        let download_url = format!(
            "https://{}/v1/workdrive/download/{}",
            self.config.download_domain(),
            file.id
        );

        // For native Zoho docs, append Office extension to local path
        let actual_local_path = if let Some((_, _, office_ext)) = file
            .attributes
            .extn
            .as_deref()
            .and_then(zoho_native_export_info)
            .or_else(|| zoho_native_export_info(&file.attributes.file_type))
        {
            if !local_path.ends_with(office_ext) {
                format!("{}{}", local_path, office_ext)
            } else {
                local_path.to_string()
            }
        } else {
            local_path.to_string()
        };

        info!("Zoho WorkDrive download: GET {}", download_url);
        let auth = self.auth_header().await?;

        let resp = self
            .client
            .get(&download_url)
            .header(AUTHORIZATION, auth)
            .header(ACCEPT, HeaderValue::from_static("*/*"))
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let status = resp.status();
        let final_url = resp.url().to_string();
        debug!(
            "Zoho WorkDrive download response: {} (content-length: {:?}, final_url: {})",
            status,
            resp.content_length(),
            final_url
        );

        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            debug!(
                "Zoho WorkDrive download error body: {}",
                log_preview(&text, 1000)
            );
            return Err(ProviderError::Other(format!(
                "Download failed ({}): {}",
                status,
                sanitize_api_error(&text)
            )));
        }

        // Streaming download: write chunks to file as they arrive
        use futures_util::StreamExt;

        let total_size = resp.content_length().unwrap_or(0);
        let mut stream = resp.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(&actual_local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Create file error: {}", e)))?;
        let mut downloaded: u64 = 0;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_http_err(|e| ProviderError::TransferFailed(e.without_url().to_string()))?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            downloaded += chunk.len() as u64;
            if let Some(ref cb) = on_progress {
                cb(downloaded, total_size);
            }
        }
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

        info!(
            "Downloaded {} to {} ({} bytes)",
            remote_path, actual_local_path, downloaded
        );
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

        let (_parent_id, found) = self
            .find_in_parent(path_is_absolute, parent_path, file_name)
            .await?;

        let file = found.ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;

        // Skip resume for native Zoho docs (exports are generated on-the-fly)
        if file
            .attributes
            .extn
            .as_deref()
            .and_then(zoho_native_export_info)
            .or_else(|| zoho_native_export_info(&file.attributes.file_type))
            .is_some()
        {
            return self.download(remote_path, local_path, on_progress).await;
        }

        let download_url = format!(
            "https://{}/v1/workdrive/download/{}",
            self.config.download_domain(),
            file.id
        );
        let this: &Self = self;
        let account = self.resume_account_for_team_user();
        super::resume_http_download(
            local_path,
            local_path,
            &super::atomic_write::ResumeSource::new(
                "zohoworkdrive",
                self.config.api_domain(),
                &super::atomic_write::ResumeSource::account(&self.profile_id, account.as_deref()),
                &file.id,
            ),
            // Each request, the restart after a resume too, takes its own
            // header and with it the account's pace.
            |range_header| {
                let download_url = &download_url;
                async move {
                    let mut req = this
                        .client
                        .get(download_url)
                        .header(AUTHORIZATION, this.auth_header().await?)
                        .header(ACCEPT, HeaderValue::from_static("*/*"));
                    if let Some(range) = range_header {
                        req = req.header("Range", range);
                    }
                    req.send()
                        .await
                        .map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))
                }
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

        let (_parent_id, found) = self
            .find_in_parent(path_is_absolute, parent_path, file_name)
            .await?;

        let file = found.ok_or_else(|| ProviderError::NotFound(remote_path.to_string()))?;

        // Check if this is a Zoho native doc: use same download URL (WorkDrive auto-converts)
        let download_url = format!(
            "https://{}/v1/workdrive/download/{}",
            self.config.download_domain(),
            file.id
        );
        info!("Zoho WorkDrive download_to_bytes: GET {}", download_url);

        let resp = self
            .client
            .get(&download_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(ACCEPT, HeaderValue::from_static("*/*"))
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            debug!(
                "Zoho WorkDrive download_to_bytes error: {}: {}",
                status,
                log_preview(&text, 500)
            );
            return Err(ProviderError::Other(format!(
                "Download failed ({}): {}",
                status,
                sanitize_api_error(&text)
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
        let path_is_absolute = remote_path.starts_with('/');
        let path = remote_path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let parent_id = self.parent_folder_id(path_is_absolute, parent_path).await?;

        // Retain this opened file for either route and all refusal retries.
        let file = tokio::fs::File::open(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Open file error: {}", e)))?;
        let file_meta = file
            .metadata()
            .await
            .map_err(|e| ProviderError::Other(format!("Metadata error: {}", e)))?;
        let total_size = file_meta.len();
        info!(
            "Zoho WorkDrive upload: parent_id={}, filename={}, size={}",
            parent_id, file_name, total_size
        );

        let cursor = super::upload_cursor::SharedUploadCursor::from_tokio(file).await;
        // Both routes stream the file and report the bytes as they go out;
        // 100 percent waits for Zoho's answer (see `UploadProgress`).
        // The executor no longer restarts the upload. Each attempt takes a
        // pacing turn. A 429 waits on WorkDrive's Retry-After, or 61 seconds
        // when that header is absent. A connection refusal stays in the
        // shared sender.
        let progress = super::upload_progress::UploadProgress::new(on_progress, total_size);

        // #347: above 250 MB the single-request endpoint answers 413, so a
        // large file goes to the upload server's stream API instead.
        if let Some(host) = large_upload_host(&self.config, total_size) {
            self.stream_upload(host, &parent_id, file_name, total_size, &cursor, &progress)
                .await?;
            progress.complete();
            info!(
                "Uploaded {} to {} via stream upload (parent_id={})",
                local_path, remote_path, parent_id
            );
            return Ok(());
        }

        // Zoho WorkDrive upload uses multipart/form-data
        // parent_id and override-name-exist go in the form body (per Zoho docs)
        let url = format!("{}/upload", self.api_base());
        let retry = self.retry.clone();
        let client = self.client.clone();
        let parent = parent_id.clone();
        let stored_name = file_name.to_string();
        // WorkDrive URL-decodes `filename`: sent as it was, `a+b.txt` was
        // stored as `a b.txt`, over a file of that name, and `a%2Bb.txt` as
        // `a+b.txt` (measured 2026-11-01). Encoded, every name decodes back
        // to itself.
        let encoded_name = upload_filename_field(file_name);

        let cursor = &cursor;
        let progress = &progress;
        // Override Accept header: upload response is NOT JSON:API format
        let resp = self
            .send_paced_upload(
                |auth| {
                    let client = client.clone();
                    let url = url.clone();
                    let stored_name = stored_name.clone();
                    let encoded_name = encoded_name.clone();
                    let parent = parent.clone();
                    async move {
                        let body = cursor
                            .attempt_body(progress, total_size)
                            .await
                            .map_err(ProviderError::IoError)?;
                        let file_part = reqwest::multipart::Part::stream(body)
                            .file_name(stored_name.clone())
                            .mime_str("application/octet-stream")
                            .map_err(|e| ProviderError::Other(format!("MIME error: {e}")))?;
                        let form = reqwest::multipart::Form::new()
                            .text("parent_id", parent.clone())
                            .text("filename", encoded_name.clone())
                            .text("override-name-exist", "true")
                            .part("content", file_part);
                        Ok(client
                            .post(&url)
                            .header(AUTHORIZATION, auth)
                            .header(ACCEPT, HeaderValue::from_static("application/json"))
                            .multipart(form))
                    }
                },
                &retry,
            )
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Upload failed ({}): {}",
                status,
                sanitize_api_error(&text)
            )));
        }

        let resp_text = resp.text().await.unwrap_or_default();
        debug!(
            "Zoho WorkDrive upload response ({}): {}",
            status,
            log_preview(&resp_text, 300)
        );

        progress.complete();

        info!(
            "Uploaded {} to {} (parent_id={})",
            local_path, remote_path, parent_id
        );
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, folder_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let (parent_id, found, before) = self
            .find_among_siblings(path_is_absolute, parent_path, folder_name)
            .await?;

        // `mkdir` is not documented as idempotent. An existing child of this
        // name is AlreadyExists, the refusal the other providers give, rather
        // than a second folder of the same name.
        if found.is_some() {
            return Err(ProviderError::AlreadyExists(path.to_string()));
        }

        // JSON:API format for folder creation
        let body = serde_json::json!({
            "data": {
                "attributes": {
                    "name": folder_name,
                    "parent_id": parent_id
                },
                "type": "files"
            }
        });

        let url = format!("{}/files", self.api_base());
        let payload = body.to_string();
        let config = self.retry.clone();
        let mut failures = 0;
        let resp = loop {
            let resp = self
                .send_api(None, Resend::RefusedOnly, |auth| {
                    self.client
                        .post(&url)
                        .header(AUTHORIZATION, auth)
                        .header(
                            CONTENT_TYPE,
                            HeaderValue::from_static("application/vnd.api+json"),
                        )
                        .body(payload.clone())
                })
                .await?;
            let status = resp.status();
            if !is_server_failure(status) {
                break resp;
            }
            // A 5xx can come after the folder was made: look for it before
            // sending the create again, or it is made twice, and before saying
            // the create failed, the last time too.
            let wait = zoho_retry_wait(status, zoho_retry_after(&resp), failures, &config);
            let text = resp.text().await.unwrap_or_default();
            info!(
                "Zoho WorkDrive answered {} to the create of {}; looking for it in {:?}",
                status, path, wait
            );
            tokio::time::sleep(wait).await;
            failures += 1;
            let siblings = self.list_folder(&parent_id).await?;
            // Made under another name (see `confirm_created_name`): without an
            // answer it may be someone else's, so it is named, not removed, and
            // the create is not sent again, which would make one more.
            let wanted = format!("{} ", folder_name.to_lowercase());
            let renamed = siblings.iter().find(|entry| {
                entry.is_folder()
                    && !before.contains(&entry.id)
                    && entry.attributes.name.to_lowercase().starts_with(&wanted)
            });
            let found = siblings.iter().find(|f| f.attributes.name == folder_name);
            if let (None, Some(renamed)) = (found, renamed) {
                return Err(ProviderError::ServerError(format!(
                    "Zoho WorkDrive answered {status} to the create of the folder {path}, and now \
                     lists the new folder '{}'. It may be the one asked for under another name: \
                     look at it before trying again. Nothing was removed.",
                    renamed.attributes.name
                )));
            }
            match found {
                Some(found) if found.is_folder() => {
                    info!("Created folder: {} (found after a {} answer)", path, status);
                    return Ok(());
                }
                Some(_) => return Err(ProviderError::AlreadyExists(path.to_string())),
                None => {}
            }
            if failures > config.max_retries {
                return Err(ProviderError::Other(format!(
                    "mkdir failed: {}",
                    sanitize_api_error(&text)
                )));
            }
        };

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "mkdir failed: {}",
                sanitize_api_error(&text)
            )));
        }

        let answer = resp.text().await.unwrap_or_default();
        self.confirm_created_name(path, folder_name, &parent_id, &before, &answer)
            .await?;
        info!("Created folder: {}", path);
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let item = self.resolve_item(path).await?;
        self.trash_at(path, &item.id).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here. The
        // folder removed is the one that listed empty, by its id: the path can
        // name another one by then.
        let folder = self.resolve_item(path).await?;
        if !folder.is_folder() {
            return Err(ProviderError::InvalidPath(format!(
                "Not a directory: {path}"
            )));
        }
        let content = self.list_folder(&folder.id).await?;
        if !content.is_empty() {
            return Err(super::directory_not_empty(path, content.len()));
        }
        self.trash_at(path, &folder.id).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // Zoho trash handles recursive deletion
        self.delete(path).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // Resolve basename → trashed file id by scanning the trash listing
        // (privatespace + team folders). The id is stored in metadata["id"]
        // by `to_remote_entry`. If multiple trashed entries share the name
        // we delete the first match (the JSON:API listing returns newest
        // first per Zoho convention).
        let basename = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(path);
        if basename.is_empty() {
            return Ok(false);
        }
        let trashed = self.list_trash().await?;
        let id = trashed
            .iter()
            .find(|e| e.name == basename)
            .and_then(|e| e.metadata.get("id").cloned());
        match id {
            Some(file_id) => {
                self.permanent_delete(&file_id).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// WorkDrive's move and rename name no conflict behaviour, so the
    /// destination is looked up first and a taken one refused.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if from.trim_end_matches('/') == to.trim_end_matches('/') {
            return Ok(());
        }
        let from_key = self.cache_key(from);
        let to_key = self.cache_key(to);
        super::refuse_occupied_destination(self, from, to).await?;
        let outcome = self.move_then_rename(from, to).await;
        // After a failure too, whichever step and however it failed (an HTTP
        // status, or a `?` on the auth header, the request or the transport):
        // a move that went through has changed paths, and a cache entry that
        // is merely stale costs one lookup, where a wrong one deletes the
        // wrong folder's files.
        self.forget_folder(from);
        self.forget_folder(to);
        if let Ok(file_id) = &outcome {
            // A root rename follows the id the resolver selected. Matching the
            // old path text misses an id alias such as /REAL for a folder
            // named Team. A name collision stays with that resolver.
            if !from_key.trim_start_matches('/').contains('/')
                && !to_key.trim_start_matches('/').contains('/')
            {
                let new_name = to_key.trim_start_matches('/').to_string();
                if let Some((_, name)) = self.team_folders.iter_mut().find(|(id, _)| id == file_id)
                {
                    *name = new_name;
                }
            }
            // Ordinary cwd follows a renamed ancestor by path, keeping its
            // identity. Legacy aliases keep their saved logical prefix.
            if !self.current_is_legacy_alias {
                let cwd = self.cache_key(&self.current_path);
                let below = format!("{from_key}/");
                if cwd == from_key {
                    self.current_path = to_key;
                } else if let Some(rest) = cwd.strip_prefix(&below) {
                    self.current_path = format!("{to_key}/{rest}");
                }
            }
        }
        outcome.map(|_| ())
    }

    /// No: WorkDrive's rename and move have no documented overwrite, so
    /// there is no one-step replace, and the callers that need one refuse
    /// before they write anything.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    /// Probe a named entry or discovered legacy root, verifying root readability
    /// instead of manufacturing a successful directory after an API failure.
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
        let path_str_is_absolute = path.starts_with('/');
        let path_str = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path_str.rfind('/') {
            (&path_str[..pos], &path_str[pos + 1..])
        } else {
            ("", path_str)
        };

        if parent_path.is_empty() && (path_str_is_absolute || self.current_path == "/") {
            // Match actual names first, as resolve_path does; only then may
            // a discovered ID stand for a legacy imported root.
            let root = match self.confirmed_team_folder(file_name).await? {
                Some(id) => Some(id),
                None => self
                    .privatespace_id
                    .is_none()
                    .then(|| self.team_folders.iter().find(|(id, _)| id == file_name))
                    .flatten()
                    .map(|(id, _)| id.clone()),
            };
            if let Some(id) = root {
                self.list_folder(&id).await?;
                return Ok(RemoteEntry::directory(
                    file_name.to_string(),
                    format!("/{file_name}"),
                ));
            }
        }

        let (parent_id, found) = self
            .find_in_parent(path_str_is_absolute, parent_path, file_name)
            .await?;

        let file = match found {
            Some(file) => file,
            None if parent_path.is_empty()
                && (path_str_is_absolute || self.current_path == "/")
                && self.is_discovered_root_id(file_name) =>
            {
                // As for the virtual root, verify it is readable. A legacy
                // imported root is not a child named after its own API id.
                if parent_id != file_name {
                    self.list_folder(file_name).await?;
                }
                return Ok(RemoteEntry::directory(
                    file_name.to_string(),
                    format!("/{file_name}"),
                ));
            }
            None => return Err(ProviderError::NotFound(path_str.to_string())),
        };

        let absolute_parent = if path_str_is_absolute {
            format!("/{parent_path}")
        } else if parent_path.is_empty() {
            self.current_path.clone()
        } else {
            format!("{}/{parent_path}", self.current_path.trim_end_matches('/'))
        };
        Ok(self.to_remote_entry(&file, &absolute_parent))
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
        // Zoho REST API doesn't need keep-alive
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        let team_name = if let Some(ref team_id) = self.team_id {
            let url = format!("{}/teams/{}", self.api_base(), team_id);
            let resp = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

            if let Ok(body) = resp.json::<JsonApiResponse<TeamResource>>().await {
                body.data.attributes.name
            } else {
                "Unknown".to_string()
            }
        } else {
            // Personal account: no team unit exists, the privatespace is the root.
            "Personal".to_string()
        };

        Ok(format!(
            "Zoho WorkDrive: Team: {}: Region: {}",
            team_name,
            self.config.region.to_uppercase()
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
        // working. The real `/files/<id>/copy` implementation lives on
        // `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_path_is_absolute = from.starts_with('/');
        let from_path = from.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = from_path.rfind('/') {
            (&from_path[..pos], &from_path[pos + 1..])
        } else {
            ("", from_path)
        };

        let (_parent_id, found) = self
            .find_in_parent(from_path_is_absolute, parent_path, file_name)
            .await?;

        let file = found.ok_or_else(|| ProviderError::NotFound(from.to_string()))?;

        // Before anything is written, as for `rename`: the copy gets its name
        // in a second call, and a taken one would leave it under another.
        super::refuse_occupied_destination(self, from, to).await?;

        // Resolve destination folder
        let to_path = to.trim_matches('/');
        let dest_parent = if let Some(pos) = to_path.rfind('/') {
            &to_path[..pos]
        } else {
            ""
        };

        let dest_id = self
            .parent_folder_id(to.starts_with('/'), dest_parent)
            .await?;

        let body = serde_json::json!({
            "data": {
                "attributes": {
                    "parent_id": dest_id
                },
                "type": "files"
            }
        });

        let url = format!("{}/files/{}/copy", self.api_base(), file.id);
        // Read first: it can renew the token and waits for its turn.
        let auth = self.auth_header().await?;
        super::copy_stop::stop_if_requested()?;
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.api+json"),
            )
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Copy failed: {}",
                resp.status()
            )));
        }

        // The copy endpoint takes only the destination folder: the copy keeps
        // the source's name. A different destination name (a paste into the
        // same folder asks for "name (copy).ext") is set on the copy by its
        // id, never by path: in the same folder the path would name the
        // original.
        let to_name = to_path.rsplit('/').next().unwrap_or(to_path);
        if !to_name.is_empty() && to_name != file_name {
            // The server has made the copy: whatever goes wrong from here is
            // a partial copy, never retried another way (a download and
            // upload would leave a second copy), and it says what is left.
            let body = resp.text().await.unwrap_or_default();
            let Some(copy_id) = answered_item_id(&body) else {
                self.forget_folder(to);
                return Err(ProviderError::PartialCopy(format!(
                    "Copied {file_name} into the destination folder, but the server did not say which item is the copy, so it keeps the name {file_name} instead of {to_name}; rename it there instead of copying again"
                )));
            };
            // An answer that names the source itself would turn the rename
            // onto the original: the copy would become a move.
            if copy_id == file.id {
                self.forget_folder(to);
                return Err(ProviderError::PartialCopy(format!(
                    "Copied {file_name} into the destination folder, but the server named the original as the copy, so nothing was renamed and the copy keeps the name {file_name} instead of {to_name}; rename it there instead of copying again"
                )));
            }
            if let Err(error) =
                super::copy_stop::finish_anyway(self.rename_file_in_place(&copy_id, to_name, to))
                    .await
            {
                self.forget_folder(to);
                return Err(ProviderError::PartialCopy(format!(
                    "Copied {file_name} into the destination folder as item {copy_id}, but whether it was named {to_name} is unknown ({error}): the server may have renamed it and lost its answer. Look at item {copy_id} in the destination folder (named {file_name} or {to_name}) and rename it there if needed, instead of copying again"
                )));
            }
            self.forget_folder(to);
        }

        info!("Copied {} to {}", from, to);
        Ok(())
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
            supports_list_links: true,
            // Revoked one link at a time through `remove_share_link_by_id`:
            // a file can carry several.
            supports_revoke: true,
            max_expiration_secs: None,
        }
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        let zoho_links = self.get_file_share_links(path).await?;
        let links = zoho_links
            .into_iter()
            .map(|zl| ShareLinkInfo {
                id: zl.id,
                url: zl.attributes.link.unwrap_or_default(),
                created_at: zl.attributes.created_time,
                expires_at: zl.attributes.expiry_date,
                password_protected: zl.attributes.is_password_protected.unwrap_or(false),
                permissions: zl.attributes.link_type,
            })
            .collect();
        Ok(links)
    }

    async fn remove_share_link_by_id(
        &mut self,
        _path: &str,
        link_id: &str,
    ) -> Result<(), ProviderError> {
        // The id becomes a URL path segment.
        if !super::is_link_id(link_id) {
            return Err(ProviderError::InvalidPath(format!(
                "Not a Zoho WorkDrive link id: {link_id}"
            )));
        }
        self.delete_share_link(link_id).await
    }

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        // Resolve path to file/folder ID
        let path_is_absolute = path.starts_with('/');
        let path = path.trim_matches('/');
        let (parent_path, file_name) = if let Some(pos) = path.rfind('/') {
            (&path[..pos], &path[pos + 1..])
        } else {
            ("", path)
        };

        let (_parent_id, found) = self
            .find_in_parent(path_is_absolute, parent_path, file_name)
            .await?;

        let file = found.ok_or_else(|| ProviderError::NotFound(path.to_string()))?;

        // Create a download link via Zoho WorkDrive Links API
        // POST /api/v1/links
        // role_id: "34" = download, "33" = view only, "32" = edit
        let role_id = match options.permissions.as_deref() {
            Some("edit") => "32",
            Some("view") => "33",
            _ => "34", // download (default)
        };
        let mut attrs = serde_json::json!({
            "resource_id": file.id,
            "link_name": file_name,
            "request_user_data": false,
            "allow_download": true,
            "role_id": role_id,
            "link_type": "download"
        });
        if let Some(ref pw) = options.password {
            attrs["password_text"] = serde_json::json!(pw);
        }
        if let Some(secs) = options.expires_in_secs {
            let expires_at = chrono::Utc::now() + chrono::Duration::seconds(secs as i64);
            attrs["expiration_date"] = serde_json::json!(expires_at.format("%Y-%m-%d").to_string());
        }
        let body = serde_json::json!({
            "data": {
                "attributes": attrs,
                "type": "links"
            }
        });

        let url = format!("{}/links", self.api_base());
        info!(
            "Zoho WorkDrive create share link: POST {} for resource {}",
            url, file.id
        );

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.api+json"),
            )
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        let status = resp.status();
        let resp_text = resp.text().await.map_http_err(|e| {
            ProviderError::Other(format!("Read response: {}", e.without_url()))
        })?;

        // The answer carries the link, and can echo the password sent:
        // the log records its status and size, never its text.
        if !status.is_success() {
            info!(
                "Zoho WorkDrive create share link failed: {} ({} bytes)",
                status,
                resp_text.len()
            );
            return Err(ProviderError::Other(format!(
                "Create share link failed: {} (an answer of {} bytes, not shown)",
                status,
                resp_text.len()
            )));
        }

        debug!(
            "Zoho WorkDrive create share link answered {} ({} bytes)",
            status,
            resp_text.len()
        );

        // Parse response to extract the link URL
        // Response shape: { "data": { "attributes": { "link": "https://..." } } }
        let parsed: serde_json::Value = serde_json::from_str(&resp_text).map_err(|e| {
            ProviderError::Other(format!(
                "Parse share link response: {}",
                super::json_parse_error(&e)
            ))
        })?;

        let link = parsed["data"]["attributes"]["link"]
            .as_str()
            .or_else(|| parsed["data"]["attributes"]["permalink"].as_str())
            .ok_or_else(|| {
                ProviderError::Other(format!(
                    "No link URL in the share link answer (an answer of {} bytes, not shown)",
                    resp_text.len()
                ))
            })?;

        info!("Zoho WorkDrive share link created for resource {}", file.id);
        Ok(ShareLinkResult {
            url: link.to_string(),
            password: None,
            expires_at: None,
        })
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        // Personal accounts have no team unit: quota comes from the user record.
        let owned_team_id = match self.team_id.clone() {
            Some(id) => id,
            None => return self.personal_storage_info().await,
        };
        let team_id = &owned_team_id;

        let url = format!("{}/teams/{}", self.api_base(), team_id);
        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Storage info failed: {}",
                resp.status()
            )));
        }

        let body = resp.text().await.map_http_err(|e| {
            ProviderError::Other(format!("Read team response: {}", e.without_url()))
        })?;

        let team: JsonApiResponse<TeamResource> = serde_json::from_str(&body).map_err(|e| {
            ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
        })?;

        let attributes = team.data.attributes;
        let mut used = attributes.storage_used;
        let mut total = attributes.storage_quota.unwrap_or(0);
        if let Ok(raw) = serde_json::from_str::<serde_json::Value>(&body) {
            used = find_byte_amount_by_keys(&raw, ZOHO_USED_QUOTA_KEYS).or(used);
            total = find_byte_amount_by_keys(&raw, ZOHO_TOTAL_QUOTA_KEYS).unwrap_or(total);
        }
        if total == 0 {
            // The lists the connect reads the team from, in its order: a user
            // refused the first may read the second.
            let own_list = self
                .account_id
                .as_ref()
                .map(|id| format!("users/{id}/teams"));
            let mut refused = None;
            for list in std::iter::once("teams".to_string()).chain(own_list) {
                let url = format!("{}/{list}", self.api_base());
                let resp = self
                    .client
                    .get(&url)
                    .header(AUTHORIZATION, self.auth_header().await?)
                    .send()
                    .await
                    .map_http_err(|e| {
                        ProviderError::ConnectionFailed(e.without_url().to_string())
                    })?;
                let status = resp.status();
                if status.is_client_error() && !matches!(status.as_u16(), 408 | 429) {
                    // Also a 401: the team record has just accepted this token.
                    refused = Some(status);
                    continue;
                }
                // The limit may be there: a list that cannot be read is an
                // error, not a team without one.
                if !status.is_success() {
                    return Err(ProviderError::Other(format!(
                        "Storage info failed: {status}"
                    )));
                }
                let body = resp.text().await.map_http_err(|e| {
                    ProviderError::Other(format!("Read teams response: {}", e.without_url()))
                })?;
                let raw: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
                    ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
                })?;
                // Neither address names this team, so without its id every
                // figure is of another one, in a list as in a single record.
                let teams = match raw.get("data") {
                    Some(serde_json::Value::Array(teams)) => teams.as_slice(),
                    Some(team) => std::slice::from_ref(team),
                    None => &[],
                };
                let this_team = teams.iter().find(|team| {
                    team.get("id").and_then(|id| id.as_str()) == Some(team_id.as_str())
                });
                if let Some(source) = this_team {
                    used = find_byte_amount_by_keys(source, ZOHO_USED_QUOTA_KEYS).or(used);
                    total =
                        find_byte_amount_by_keys(source, ZOHO_TOTAL_QUOTA_KEYS).unwrap_or(total);
                    break;
                }
            }
            // Refused the limit, the used bytes stand without one. With none
            // there is nothing to report, and an answer of zeros would read as
            // an account without a quota.
            if let Some(status) = refused.filter(|_| total == 0 && used.unwrap_or(0) == 0) {
                return Err(ProviderError::PermissionDenied(format!(
                    "Storage info refused: {status}"
                )));
            }
        }
        let used = used.unwrap_or(0);
        if total > 0 && used > total {
            total = used;
        }
        let free = total.saturating_sub(used);

        Ok(StorageInfo {
            used,
            total,
            free,
            versioning_bytes: None,
        })
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // The search API answers outside the folder or without the hit's real
        // path, and a caller acts on that path.
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let root = super::search_root(&self.current_path, path);
        if root != "/" {
            let started = std::time::Instant::now();
            let resolved = self.resolve_path_with_listing(&root).await?;
            if resolved.alias_derived {
                // Precedence is fresh at the start of this single operation.
                // Later independent calls still recheck it immediately.
                return self
                    .find_alias_walk(&root, resolved, pattern, started)
                    .await;
            }
        }
        super::find_by_walk(self, path, pattern).await
    }

    // ── Versioning ────────────────────────────────────────────────────────

    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        let file_id = self.resolve_file_id(path).await?;

        // Every page, as for a folder ([`next_page_cursor`]): a listing cut
        // at its first page would refuse a restore of an older version as
        // not listed.
        let base = format!("{}/files/{}/versions", self.api_base(), file_id);
        let mut data = Vec::new();
        let mut next: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        let mut budget = super::VersionListingBudget::default();
        loop {
            // The documented first cursor (`0`) and the page size go with
            // every page, as for a folder: without a limit the server's own
            // page size would decide when a page is full.
            let url = format!(
                "{base}?page%5Blimit%5D={LIST_PAGE_LIMIT}&page%5Bnext%5D={}",
                urlencoding::encode(next.as_deref().unwrap_or("0"))
            );
            info!(
                "Zoho WorkDrive list versions of {path}: page {}",
                seen.len() + 1
            );

            let resp = self
                .client
                .get(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

            let status = resp.status();
            let body = super::version_listing_text_with(resp, |e| {
                body_broke_off("List versions failed", e)
            })
            .await;

            if !status.is_success() {
                return Err(ProviderError::Other(format!(
                    "List versions of {path} failed ({status}): an answer of {} bytes, not shown",
                    body.map(|b| b.len()).unwrap_or_default()
                )));
            }
            let body = body?;
            budget.count(body.len(), path)?;
            debug!(
                "Zoho WorkDrive versions page {}: {} bytes",
                seen.len() + 1,
                body.len()
            );

            let page: VersionsPage = serde_json::from_str(&body).map_err(|e| {
                ProviderError::ParseError(format!(
                    "Parse versions of {path}: {} (an answer of {} bytes, not shown)",
                    super::json_parse_error(&e),
                    body.len()
                ))
            })?;
            let cursor = next_page_cursor(page.links.as_ref(), page.data.len())
                .map_err(|e| ProviderError::ParseError(format!("Versions of {path}: {e}")))?;
            data.extend(page.data);
            match cursor {
                Some(cursor) if seen.insert(cursor.clone()) => {
                    if seen.len() >= super::VERSION_LISTING_MAX_PAGES {
                        return Err(super::version_listing_too_long(path));
                    }
                    next = Some(cursor)
                }
                Some(_) => {
                    return Err(ProviderError::ParseError(
                        "Zoho WorkDrive versions pagination did not advance".into(),
                    ))
                }
                None => break,
            }
        }

        versions_in_dialog_order(&file_id, data)
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        let file_id = self.resolve_file_id(path).await?;
        let label = super::version_label_of_file(version_id, &file_id, path)?;

        // Download specific version via download domain with version parameter
        let download_url = format!(
            "{}/v1/workdrive/download/{}?version={}",
            self.download_base(),
            file_id,
            urlencoding::encode(label)
        );
        info!("Zoho WorkDrive download version: GET {}", download_url);

        let resp = self
            .client
            .get(&download_url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(ACCEPT, HeaderValue::from_static("*/*"))
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = super::version_listing_text(resp).await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "Version download failed ({}): {}",
                status,
                sanitize_api_error(&text)
            )));
        }

        use futures_util::StreamExt;

        super::require_whole_version_body(&resp, "Download version failed")?;
        let mut stream = resp.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Create file error: {}", e)))?;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_http_err(|e| ProviderError::TransferFailed(e.without_url().to_string()))?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        }
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

        info!(
            "Downloaded version {} of {} to {}",
            version_id, path, local_path
        );
        Ok(())
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        let selected = super::refuse_a_restore_that_changes_nothing(self, path, version_id).await?;
        let file_id = self.resolve_file_id(path).await?;
        let label = super::version_label_of_file(version_id, &file_id, path)?;

        // The documented route: POST /versions, `revert_to` the version number.
        let url = format!("{}/versions", self.api_base());
        info!("Zoho WorkDrive restore version: POST {}", url);

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(
                CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.api+json"),
            )
            .body(restore_version_body(&file_id, label))
            .send()
            .await
            // The revert takes no precondition: a timeout may come after
            // WorkDrive made the version current.
            .map_err(|e| super::change_send_error(e, &format!("the restore of {path}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            if let Some(unknown) =
                super::gateway_left_unknown(status, &format!("the restore of {path}"))
            {
                return Err(unknown);
            }
            let text = super::version_listing_text(resp).await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Restore version failed ({}): {}",
                status,
                sanitize_api_error(&text)
            )));
        }

        info!("Restored version {} of {}", version_id, path);
        // The answer names the version the restore made: that one must be
        // on top after it, not an upload of the same size by someone else.
        // WorkDrive's answer names the version it made: one that cannot be
        // read, or names none, leaves the restore accepted but unconfirmed,
        // never confirmed by a row of the same size someone else wrote.
        let made = super::version_listing_text(resp)
            .await
            .ok()
            .and_then(|body| zoho_made_version(&body))
            .map(|label| super::bind_version_to_file(&file_id, &label));
        let Some(made) = made else {
            return Err(super::applied_unconfirmed(format!(
                "WorkDrive accepted the restore of version {version_id} of {path}, but its \
                 answer named no version, so the restore is not confirmed: list its versions \
                 again before restoring again"
            )));
        };
        let preflight = selected.made_current(Some(made));
        super::confirm_version_restored(self, path, Some(&preflight)).await
    }

    fn supports_versions(&self) -> bool {
        true
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T09): intentionally NotSupported
        // by design on Zoho WorkDrive.
        //
        // `upload()` streams the whole file in one request: `POST /upload` up
        // to 250 MB, and the upload server's stream API above that (#347).
        // Zoho also documents a Chunk File Upload API, recommended above
        // 1 GB, built on upload sessions; it is not wired here, so there is
        // no per-part primitive to advertise, and a fake multipart wrapper
        // would buffer chunks in memory without adding real resumability.
        // Wiring the chunk API is the place to re-evaluate this.
        super::TransferOptimizationHints {
            supports_resume_download: true,
            ..Default::default()
        }
    }
}

/// The id of the item a WorkDrive copy or create made, from its answer:
/// `data` is one resource object or a list of them, and the id is the
/// object's `id` (some answers carry it as `attributes.resource_id`). It
/// becomes a path segment of the request that follows, so anything but a plain
/// id names no item: `../files/other` would change another one.
fn answered_item_id(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let item = match &value["data"] {
        serde_json::Value::Array(items) => items.first()?.clone(),
        other => other.clone(),
    };
    item["id"]
        .as_str()
        .or_else(|| item["attributes"]["resource_id"].as_str())
        .filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The export's root-folder discovery scopes its OAuth manager to the
    /// captured account: with the active account switched to another one, a
    /// provider built the way `rclone_root_folder_id_for_export` builds it
    /// still reads the CAPTURED account's token, never the active one's.
    #[tokio::test]
    async fn the_export_provider_reads_tokens_for_the_captured_account_across_a_switch() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::zoho_workdrive::tests::the_export_provider_reads_tokens_for_the_captured_account_across_a_switch",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        crate::credential_store::CredentialStore::clear_cache();
        crate::credential_store::CredentialStore::bootstrap_master_password(
            "synthetic zoho export master",
        )
        .unwrap();
        crate::credential_store::CredentialStore::unlock_with_master(
            "synthetic zoho export master",
            None,
        )
        .unwrap();
        let store = crate::credential_store::CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        for (user, token) in [(first, "FIRST-TOKEN"), (second, "SECOND-TOKEN")] {
            OAuth2Manager::new()
                .with_credential_user(Some(user))
                .store_tokens(
                    OAuthProvider::ZohoWorkdrive,
                    "shared-zoho",
                    &crate::providers::oauth2::StoredTokens {
                        access_token: token.into(),
                        refresh_token: None,
                        expires_at: None,
                        token_type: "Bearer".into(),
                        scopes: vec![],
                    },
                )
                .unwrap();
        }
        crate::user_partitions::set_active_user(&conn, first).unwrap();
        drop(conn);

        // The export captured `second`; the active account stays `first`.
        let captured = second;
        let provider = ZohoWorkdriveProvider::new(ZohoWorkdriveConfig::new("cid", "csecret", "us"))
            .with_profile_id("shared-zoho")
            .with_credential_user(Some(captured));
        let tokens = provider
            .oauth_manager
            .load_tokens(OAuthProvider::ZohoWorkdrive, "shared-zoho")
            .unwrap();
        assert_eq!(
            tokens.access_token, "SECOND-TOKEN",
            "the captured account's token must be read even with another account active"
        );

        // Control: no captured account follows the active one.
        let provider = ZohoWorkdriveProvider::new(ZohoWorkdriveConfig::new("cid", "csecret", "us"))
            .with_profile_id("shared-zoho");
        let tokens = provider
            .oauth_manager
            .load_tokens(OAuthProvider::ZohoWorkdrive, "shared-zoho")
            .unwrap();
        assert_eq!(tokens.access_token, "FIRST-TOKEN");

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        crate::credential_store::CredentialStore::clear_cache();
    }

    /// A search skips a folder that is gone and stops on what may speak of the
    /// session, and a 403 is not told apart from that here.
    #[test]
    fn a_failed_listing_is_the_folders_only_when_zoho_says_it_is_not_there() {
        let failure = |status| list_folder_failure(status, "id", "{}");
        assert!(matches!(
            failure(reqwest::StatusCode::NOT_FOUND),
            ProviderError::NotFound(_)
        ));
        for status in [
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        ] {
            assert!(
                matches!(failure(status), ProviderError::Other(_)),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn probe_contract_zoho_root_is_not_a_missing_child() {
        let app = axum::Router::new().fallback(axum::routing::get(|| async { r#"{"data":[]}"# }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.current_folder_id = "ROOT".into();
        provider.folder_cache.insert("/".into(), "ROOT".into());
        provider.team_folders.push(("T".into(), "Team".into()));
        assert_eq!(provider.list("/").await.unwrap().len(), 1);
        let outcome = provider.stat("/").await;
        server.abort();
        assert!(
            matches!(outcome, Ok(ref root) if root.is_dir),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn probe_contract_zoho_cannot_hide_a_refused_privatespace() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { (axum::http::StatusCode::FORBIDDEN, "refused") }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.team_folders.push(("T".into(), "Team".into()));
        provider.privatespace_id = Some("PS".into());
        let outcome = provider.list("/").await;
        server.abort();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            outcome.is_err(),
            "a partial root cannot prove absence: {outcome:?}"
        );
    }

    /// WorkDrive's answer to `GET /files/REAL` for the active team folder `Team`.
    const TEAM_REAL_TEAM: &str =
        r#"{"data":{"id":"REAL","attributes":{"name":"Team","status":1}}}"#;
    /// WorkDrive's answer to `GET /files/REAL` for the active team folder `WS`.
    const TEAM_REAL_WS: &str = r#"{"data":{"id":"REAL","attributes":{"name":"WS","status":1}}}"#;
    /// WorkDrive's answer to `GET /files/WS` for the active team folder `Team`.
    const TEAM_WS_TEAM: &str = r#"{"data":{"id":"WS","attributes":{"name":"Team","status":1}}}"#;
    /// WorkDrive's answer to `GET /files/REAL` once the team folder is renamed `new`.
    const TEAM_REAL_NEW: &str = r#"{"data":{"id":"REAL","attributes":{"name":"new","status":1}}}"#;

    fn config(region: &str) -> ZohoWorkdriveConfig {
        ZohoWorkdriveConfig::new("cid", "csec", region)
    }

    /// A saved rclone start folder can predate the importer correction. The
    /// root id is meaningful only when discovery found it for this account;
    /// paths below it must still walk by name, through the proper endpoint.
    #[tokio::test]
    async fn legacy_imported_root_ids_open_and_children_keep_real_paths() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::get(
            move |uri: axum::http::Uri| {
                seen.lock().unwrap().push(uri.path().to_string());
                async move {
                    let body = match uri.path() {
                        "/workdrive/api/v1/privatespace/PS/files" => r#"{"data":[{"id":"DOCS","attributes":{"name":"docs","type":"folder"}}]}"#,
                        "/workdrive/api/v1/files/WS/files" => r#"{"data":[{"id":"TEAM_DOCS","attributes":{"name":"docs","type":"folder"}}]}"#,
                        "/workdrive/api/v1/files/DOCS/files" => r#"{"data":[{"id":"PRIVATE_FILE","attributes":{"name":"keep.txt","type":"file"}}]}"#,
                        "/workdrive/api/v1/files/TEAM_DOCS/files" => r#"{"data":[{"id":"TEAM_FILE","attributes":{"name":"team.txt","type":"file"}}]}"#,
                        _ => return (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint"),
                    };
                    (axum::http::StatusCode::OK, body)
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        p.team_folders.push(("WS".into(), "Team".into()));

        for root in ["PS", "WS"] {
            let meta = p
                .stat(&format!("/{root}"))
                .await
                .expect("legacy root metadata");
            assert!(meta.is_dir);
            assert_eq!(meta.path, format!("/{root}"));
            p.cd(root).await.expect("legacy start folder opens");
            assert_eq!(p.pwd().await.unwrap(), format!("/{root}"));
            let files = p.list(&format!("/{root}/docs")).await.unwrap();
            assert_eq!(files.len(), 1);
            let name = if root == "PS" { "keep.txt" } else { "team.txt" };
            assert_eq!(files[0].name, name);
            assert_eq!(files[0].path, format!("/{root}/docs/{name}"));
            let relative = p.list("docs").await.unwrap();
            assert_eq!(relative[0].name, name);
            assert_eq!(relative[0].path, format!("/{root}/docs/{name}"));
            assert_eq!(
                p.resolve_path(&format!("/{root}/docs")).await.unwrap(),
                if root == "PS" { "DOCS" } else { "TEAM_DOCS" }
            );
            p.cd("/").await.unwrap();
        }
        assert!(matches!(
            p.resolve_path("/UNKNOWN_ID").await,
            Err(ProviderError::NotFound(_))
        ));
        assert!(!calls
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.contains("UNKNOWN_ID")));
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .any(|path| path == "/workdrive/api/v1/files/WS/files"));
        server.abort();
    }

    /// Team-only discovery yields a synthetic root: never list the team ID
    /// as a folder, and keep absolute metadata paths after changing cwd.
    #[tokio::test]
    async fn team_only_legacy_roots_and_child_metadata_use_discovered_folders() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            seen.lock().unwrap().push(uri.path().to_string());
            async move {
                let body = match uri.path() {
                    "/workdrive/api/v1/files/WS" => TEAM_WS_TEAM,
                    "/workdrive/api/v1/files/REAL" => TEAM_REAL_WS,
                    "/workdrive/api/v1/files/WS/files" => {
                        r#"{"data":[{"id":"DOCS","attributes":{"name":"docs","type":"folder"}}]}"#
                    }
                    "/workdrive/api/v1/files/DOCS/files" => {
                        r#"{"data":[{"id":"FILE","attributes":{"name":"keep.txt","type":"file"}}]}"#
                    }
                    "/workdrive/api/v1/files/REAL/files" => r#"{"data":[]}"#,
                    _ => return (axum::http::StatusCode::NOT_FOUND, "team id is not a folder"),
                };
                (axum::http::StatusCode::OK, body)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.current_folder_id = "TEAM".into();
        p.folder_cache.insert("/".into(), "TEAM".into());
        p.team_folders.push(("WS".into(), "Team".into()));
        assert_eq!(p.resolve_path("/WS/docs").await.unwrap(), "DOCS");
        for path in ["/WS", "/Team", "/WS/docs"] {
            let entry = p.stat(path).await.unwrap();
            assert!(entry.is_dir);
            assert_eq!(entry.path, path);
        }
        p.cd("/WS/docs").await.unwrap();
        assert_eq!(p.stat("keep.txt").await.unwrap().path, "/WS/docs/keep.txt");
        assert_eq!(
            p.stat("/WS/docs/keep.txt").await.unwrap().path,
            "/WS/docs/keep.txt"
        );
        p.cd("/").await.unwrap();
        p.team_folders.push(("REAL".into(), "WS".into()));
        assert_eq!(p.resolve_path("/WS").await.unwrap(), "REAL");
        p.stat("/WS").await.unwrap();
        assert!(!calls
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.contains("/files/TEAM/files")));
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.contains("/files/REAL/files")));
        server.abort();
    }

    /// Each alias operation rechecks names and access, but its target listing
    /// must not be fetched twice (especially under the per-folder quota).
    #[tokio::test]
    async fn alias_listings_reuse_only_the_current_operations_probe() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            seen.lock().unwrap().push(uri.path().to_string());
            async { (axum::http::StatusCode::OK, r#"{"data":[]}"#) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (private, alias, target) in [
            (None, "WS", "/workdrive/api/v1/files/WS/files"),
            (Some("PS"), "PS", "/workdrive/api/v1/privatespace/PS/files"),
            (Some("PS"), "WS", "/workdrive/api/v1/files/WS/files"),
        ] {
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.endpoint_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("test-token".into());
            p.connected = true;
            p.privatespace_id = private.map(str::to_string);
            p.current_folder_id = private.unwrap_or("TEAM").into();
            p.folder_cache
                .insert("/".into(), p.current_folder_id.clone());
            p.team_folders.push(("WS".into(), "Team".into()));
            for _ in 0..2 {
                calls.lock().unwrap().clear();
                p.list(&format!("/{alias}")).await.unwrap();
                assert_eq!(
                    calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|s| *s == target)
                        .count(),
                    1
                );
                assert!(!p.folder_cache.contains_key(&format!("/{alias}")));
            }
        }
        server.abort();
    }

    /// A probe of the alias parent also answers child resolution/name checks.
    #[tokio::test]
    async fn alias_child_and_parent_name_checks_fetch_each_folder_once() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            seen.lock().unwrap().push(uri.path().to_string());
            async move {
                let body = if uri.path().contains("/files/CHILD/") {
                    r#"{"data":[{"id":"LEAF","attributes":{"name":"leaf.txt","type":"file"}}]}"#
                } else {
                    r#"{"data":[{"id":"CHILD","attributes":{"name":"child","type":"folder"}},{"id":"EXISTING","attributes":{"name":"existing","type":"folder"}}]}"#
                };
                (axum::http::StatusCode::OK, body)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (private, alias, target) in [
            (None, "WS", "/workdrive/api/v1/files/WS/files"),
            (Some("PS"), "PS", "/workdrive/api/v1/privatespace/PS/files"),
            (Some("PS"), "WS", "/workdrive/api/v1/files/WS/files"),
        ] {
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.endpoint_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("test-token".into());
            p.connected = true;
            p.privatespace_id = private.map(str::to_string);
            p.current_folder_id = private.unwrap_or("TEAM").into();
            p.folder_cache
                .insert("/".into(), p.current_folder_id.clone());
            p.team_folders.push(("WS".into(), "Team".into()));
            for operation in 0..3 {
                calls.lock().unwrap().clear();
                match operation {
                    0 => assert_eq!(
                        p.list(&format!("/{alias}/child")).await.unwrap()[0].name,
                        "leaf.txt"
                    ),
                    1 => assert!(matches!(
                        p.mkdir(&format!("/{alias}/existing")).await,
                        Err(ProviderError::AlreadyExists(_))
                    )),
                    _ => assert_eq!(
                        p.stat(&format!("/{alias}/existing"))
                            .await
                            .unwrap()
                            .metadata
                            .get("id")
                            .map(String::as_str),
                        Some("EXISTING")
                    ),
                }
                assert_eq!(
                    calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|s| *s == target)
                        .count(),
                    1
                );
                assert!(!p.folder_cache.contains_key(&format!("/{alias}")));
                assert!(!p.folder_cache.contains_key(&format!("/{alias}/child")));
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn a_revoked_named_or_cached_folder_cannot_change_cwd() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let readable = Arc::new(AtomicBool::new(true));
        let served = readable.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let allowed = !uri.path().contains("/files/WS/") || served.load(Ordering::SeqCst);
            let detail = uri.path() == "/workdrive/api/v1/files/WS";
            async move {
                if detail {
                    (axum::http::StatusCode::OK, TEAM_WS_TEAM)
                } else if allowed {
                    (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                } else {
                    (axum::http::StatusCode::FORBIDDEN, "access revoked")
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for private in [None, Some("PS")] {
            for cached in [false, true] {
                let mut p = ZohoWorkdriveProvider::new(config("com"));
                p.endpoint_override = Some(format!("http://{addr}"));
                p.test_access_token = Some("test-token".into());
                p.connected = true;
                p.privatespace_id = private.map(str::to_string);
                let root = private.unwrap_or("TEAM");
                p.current_folder_id = root.into();
                p.folder_cache.insert("/".into(), root.into());
                p.team_folders.push(("WS".into(), "Team".into()));
                if cached {
                    p.folder_cache.insert("/Team".into(), "WS".into());
                }
                readable.store(false, Ordering::SeqCst);
                assert!(p.cd("/Team").await.is_err());
                assert_eq!(p.current_path, "/");
                assert_eq!(p.current_folder_id, root);
                readable.store(true, Ordering::SeqCst);
                p.cd("/Team").await.unwrap();
                assert_eq!(p.current_folder_id, "WS");
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn team_only_unknown_name_is_absent() {
        let app = axum::Router::new().route(
            "/workdrive/api/v1/files/TEAM/files",
            axum::routing::get(|| async {
                (axum::http::StatusCode::NOT_FOUND, "team id is not a folder")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.current_folder_id = "TEAM".into();
        p.folder_cache.insert("/".into(), "TEAM".into());
        p.team_folders.push(("WS".into(), "Team".into()));
        assert!(!p.exists("/NOPE").await.unwrap());
        server.abort();
    }

    /// An absolute name absent from a team-only synthetic root cannot refer
    /// to a same-named child of cwd, nor seed a wrong absolute cache entry.
    #[tokio::test]
    async fn team_only_absolute_names_never_use_children_of_the_current_folder() {
        let (mut provider, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "WS" => vec![("DOCS", "docs", true)],
                "DOCS" => vec![("SUB", "sub", true)],
                "SUB" => vec![("FILE", "x", false)],
                _ => panic!("unexpected listing {id}"),
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        provider.current_folder_id = "TEAM".into();
        provider.folder_cache.insert("/".into(), "TEAM".into());
        provider.team_folders.push(("WS".into(), "Team".into()));
        PLACED.with(|placed| {
            placed
                .borrow_mut()
                .insert("WS".into(), ("Team".into(), "TEAM".into()))
        });
        provider.cd("/Team/docs").await.unwrap();
        assert_eq!(provider.current_folder_id, "DOCS");
        let before = requests.lock().unwrap().len();
        assert!(matches!(
            provider.resolve_path("/sub").await,
            Err(ProviderError::NotFound(_))
        ));
        assert!(matches!(
            provider.delete("/sub/x").await,
            Err(ProviderError::NotFound(_))
        ));
        assert!(matches!(
            provider.mkdir("/sub/y").await,
            Err(ProviderError::NotFound(_))
        ));
        assert!(matches!(
            provider.rename("/sub", "/renamed").await,
            Err(ProviderError::NotFound(_))
        ));
        assert_eq!(
            requests.lock().unwrap().len(),
            before,
            "no reads or writes below cwd for absolute /sub"
        );
        assert!(!provider.folder_cache.contains_key("/sub"));
        assert_eq!(provider.current_path, "/Team/docs");
        server.abort();
    }

    /// Discovery is not a current access check: a revoked root must leave
    /// navigation unchanged, with or without a separate private space.
    #[tokio::test]
    async fn a_revoked_legacy_root_cannot_change_the_working_directory() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let readable = Arc::new(AtomicBool::new(true));
        let served = readable.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let readable = served.load(Ordering::SeqCst);
            async move {
                match uri.path() {
                    "/workdrive/api/v1/privatespace/PS/files" => {
                        (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                    }
                    "/workdrive/api/v1/files/WS/files" if readable => {
                        (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                    }
                    _ => (axum::http::StatusCode::FORBIDDEN, "access revoked"),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for private in [None, Some("PS")] {
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.endpoint_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("test-token".into());
            p.connected = true;
            p.privatespace_id = private.map(str::to_string);
            let root = private.unwrap_or("TEAM");
            p.current_folder_id = root.into();
            p.folder_cache.insert("/".into(), root.into());
            p.team_folders.push(("WS".into(), "Team".into()));
            readable.store(true, Ordering::SeqCst);
            p.cd("/WS").await.unwrap();
            assert_eq!(p.pwd().await.unwrap(), "/WS");
            assert!(!p.folder_cache.contains_key("/WS"));
            p.cd("/").await.unwrap();
            readable.store(false, Ordering::SeqCst);
            assert!(p.cd("/WS").await.is_err());
            assert_eq!(p.pwd().await.unwrap(), "/");
            assert_eq!(p.current_folder_id, root);
            assert!(!p.folder_cache.contains_key("/WS"));
        }
        server.abort();
    }

    /// Stat and navigation must select a team-folder name before an ID
    /// alias or private-space child with the same spelling.
    #[tokio::test]
    async fn private_space_stat_preserves_team_folder_name_precedence() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let served = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            served.lock().unwrap().push(uri.path().to_string());
            async move {
                match uri.path() {
                    "/workdrive/api/v1/files/WS" => (axum::http::StatusCode::OK, TEAM_WS_TEAM),
                    "/workdrive/api/v1/files/REAL" => (axum::http::StatusCode::OK, TEAM_REAL_WS),
                    "/workdrive/api/v1/files/REAL/files" => (axum::http::StatusCode::OK, r#"{"data":[{"id":"FILE","attributes":{"name":"keep.txt","type":"file"}}]}"#),
                    "/workdrive/api/v1/privatespace/PS/files" => (axum::http::StatusCode::OK, r#"{"data":[{"id":"PRIVATE_CHILD","attributes":{"name":"WS","type":"folder"}}]}"#),
                    _ => (axum::http::StatusCode::FORBIDDEN, "wrong root selected"),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        p.team_folders = vec![("WS".into(), "Team".into()), ("REAL".into(), "WS".into())];
        assert_eq!(p.stat("/WS").await.unwrap().path, "/WS");
        assert!(p.exists("/WS").await.unwrap());
        assert_eq!(p.resolve_path("/WS").await.unwrap(), "REAL");
        assert_eq!(p.list("/WS").await.unwrap()[0].path, "/WS/keep.txt");
        p.cd("/WS").await.unwrap();
        assert_eq!(p.current_folder_id, "REAL");
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .all(|path| path == "/workdrive/api/v1/files/REAL/files"
                || path == "/workdrive/api/v1/files/REAL"));
        server.abort();
    }

    /// A virtual team root has discovered children, not a /files/TEAM/files
    /// namespace. Absolute/relative share lookups use the same discovered ID.
    #[tokio::test]
    async fn team_only_root_share_links_use_discovered_names_and_ids() {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            recorded.lock().unwrap().push(uri.path().to_string());
            async move {
                match uri.path() {
                    "/workdrive/api/v1/files/REAL" => (axum::http::StatusCode::OK, TEAM_REAL_TEAM),
                    "/workdrive/api/v1/files/REAL/files" | "/workdrive/api/v1/files/REAL/links" => {
                        (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                    }
                    _ => (axum::http::StatusCode::FORBIDDEN, "team ID is not a folder"),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.current_folder_id = "TEAM".into();
        p.folder_cache.insert("/".into(), "TEAM".into());
        p.team_folders = vec![("REAL".into(), "Team".into())];
        for path in ["/Team", "Team", "/REAL", "REAL"] {
            assert!(p.get_file_share_links(path).await.unwrap().is_empty());
        }
        let before = calls.lock().unwrap().len();
        for path in ["/unknown", "unknown"] {
            assert!(matches!(
                p.get_file_share_links(path).await,
                Err(ProviderError::NotFound(_))
            ));
        }
        assert_eq!(calls.lock().unwrap().len(), before);
        assert!(calls
            .lock()
            .unwrap()
            .iter()
            .all(|path| path.contains("/REAL/") || path == "/workdrive/api/v1/files/REAL"));
        server.abort();
    }

    /// A collision is one root entry for every operation: a mutation may not
    /// trash or rename the private child hidden by a discovered team name.
    #[tokio::test]
    async fn root_name_collision_delete_and_rename_select_the_team_folder() {
        use std::sync::{Arc, Mutex};
        for operation in ["delete", "rename"] {
            for path in ["/WS", "WS"] {
                let mutations = Arc::new(Mutex::new(Vec::new()));
                let recorded = mutations.clone();
                let app = axum::Router::new().fallback(axum::routing::any(
                    move |method: axum::http::Method, uri: axum::http::Uri| {
                        let recorded = recorded.clone();
                        async move {
                            let renamed = !recorded.lock().unwrap().is_empty();
                            if method != axum::http::Method::GET {
                                recorded.lock().unwrap().push((method.to_string(), uri.path().to_string()));
                                return if uri.path() == "/workdrive/api/v1/files/REAL" {
                                    (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                                } else { (axum::http::StatusCode::FORBIDDEN, "wrong mutation target") };
                            }
                            match uri.path() {
                                "/workdrive/api/v1/files/WS" => (axum::http::StatusCode::OK, TEAM_WS_TEAM),
                                "/workdrive/api/v1/files/REAL" if renamed => (axum::http::StatusCode::OK, TEAM_REAL_NEW),
                                "/workdrive/api/v1/files/REAL" => (axum::http::StatusCode::OK, TEAM_REAL_WS),
                                "/workdrive/api/v1/files/REAL/files" =>
                                    (axum::http::StatusCode::OK, r#"{"data":[]}"#),
                                "/workdrive/api/v1/privatespace/PS/files" =>
                                    (axum::http::StatusCode::OK, r#"{"data":[{"id":"PRIVATE_CHILD","attributes":{"name":"WS","type":"folder"}}]}"#),
                                _ => (axum::http::StatusCode::FORBIDDEN, "wrong listing target"),
                            }
                        }
                    }
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut p = ZohoWorkdriveProvider::new(config("com"));
                p.endpoint_override = Some(format!("http://{addr}"));
                p.test_access_token = Some("test-token".into());
                p.connected = true;
                p.privatespace_id = Some("PS".into());
                p.current_folder_id = "PS".into();
                p.folder_cache.insert("/".into(), "PS".into());
                p.team_folders = vec![("WS".into(), "Team".into()), ("REAL".into(), "WS".into())];
                assert_eq!(p.stat(path).await.unwrap().path, "/WS");
                if operation == "delete" {
                    p.delete(path).await.unwrap();
                } else {
                    p.rename(path, "/new").await.unwrap();
                    assert_eq!(p.resolve_path("/new").await.unwrap(), "REAL");
                }
                assert_eq!(
                    *mutations.lock().unwrap(),
                    [("PATCH".into(), "/workdrive/api/v1/files/REAL".into())]
                );
                assert_eq!(p.current_folder_id, "PS");
                assert_eq!(p.pwd().await.unwrap(), "/");
                server.abort();
            }
        }
    }

    /// `/REAL` is the discovered id of a folder named Team. The root follows
    /// the renamed id, whether the request used that id or the old name.
    #[tokio::test]
    async fn team_only_id_rename_updates_the_discovered_root_name() {
        for source in ["/REAL", "/Team"] {
            let renamed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let seen = renamed.clone();
                    async move {
                        if method == axum::http::Method::PATCH
                            && uri.path() == "/workdrive/api/v1/files/REAL"
                        {
                            seen.store(true, std::sync::atomic::Ordering::SeqCst);
                            return (axum::http::StatusCode::OK, r#"{"data":[]}"#);
                        }
                        match uri.path() {
                            "/workdrive/api/v1/files/REAL" => (
                                axum::http::StatusCode::OK,
                                if seen.load(std::sync::atomic::Ordering::SeqCst) {
                                    TEAM_REAL_NEW
                                } else {
                                    TEAM_REAL_TEAM
                                },
                            ),
                            "/workdrive/api/v1/files/REAL/files" => {
                                (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                            }
                            _ => (axum::http::StatusCode::FORBIDDEN, "team ID is not a folder"),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.endpoint_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("test-token".into());
            p.connected = true;
            p.current_folder_id = "TEAM".into();
            p.folder_cache.insert("/".into(), "TEAM".into());
            p.team_folders = vec![("REAL".into(), "Team".into())];
            p.rename(source, "/new").await.unwrap();
            assert_eq!(p.team_folders, vec![("REAL".into(), "new".into())]);
            let paths: Vec<_> = p
                .list("/")
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.path)
                .collect();
            assert_eq!(paths, vec!["/new".to_string()]);
            assert!(matches!(
                p.stat("/Team").await,
                Err(ProviderError::NotFound(_))
            ));
            assert_eq!(p.resolve_path("/new").await.unwrap(), "REAL");
            server.abort();
        }
    }

    /// Trashing a discovered team folder removes it from the root. The trash
    /// scan still queries that id.
    #[tokio::test]
    async fn deleted_team_folder_leaves_the_root_and_stays_in_the_trash_scan() {
        use std::sync::{Arc, Mutex};
        for source in ["/Team", "/REAL"] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let recorded = calls.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let recorded = recorded.clone();
                    async move {
                        recorded.lock().unwrap().push(uri.path().to_string());
                        if method == axum::http::Method::PATCH
                            && uri.path() == "/workdrive/api/v1/files/REAL"
                        {
                            return (axum::http::StatusCode::OK, r#"{"data":[]}"#);
                        }
                        match uri.path() {
                            "/workdrive/api/v1/files/REAL" => {
                                (axum::http::StatusCode::OK, TEAM_REAL_TEAM)
                            }
                            "/workdrive/api/v1/files/REAL/files"
                            | "/workdrive/api/v1/teamfolders/REAL/trashedfiles" => {
                                (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                            }
                            _ => (axum::http::StatusCode::FORBIDDEN, "team ID is not a folder"),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.endpoint_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("test-token".into());
            p.connected = true;
            p.current_folder_id = "TEAM".into();
            p.folder_cache.insert("/".into(), "TEAM".into());
            p.team_folders = vec![("REAL".into(), "Team".into())];
            p.delete(source).await.unwrap();
            assert!(p.team_folders.is_empty());
            assert_eq!(p.trashed_team_folders, vec![("REAL".into(), "Team".into())]);
            assert!(p.list("/").await.unwrap().is_empty());
            assert!(matches!(
                p.stat("/Team").await,
                Err(ProviderError::NotFound(_))
            ));
            assert!(matches!(
                p.stat("/REAL").await,
                Err(ProviderError::NotFound(_))
            ));
            p.list_trash().await.unwrap();
            let seen = calls.lock().unwrap().clone();
            assert!(
                seen.iter()
                    .any(|path| path == "/workdrive/api/v1/teamfolders/REAL/trashedfiles"),
                "{seen:?}"
            );
            assert!(seen.iter().all(|path| !path.contains("/TEAM")), "{seen:?}");
            server.abort();
        }
    }

    /// Renaming cwd or its ancestor follows the new name only on success;
    /// relative navigation must work without restoring stale old-name caches.
    #[tokio::test]
    async fn ordinary_cwd_follows_a_successful_rename_but_not_a_refusal() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        for nested in [false, true] {
            for refused in [false, true] {
                let renamed = Arc::new(AtomicBool::new(false));
                let served = renamed.clone();
                let app = axum::Router::new().fallback(axum::routing::any(
                    move |method: axum::http::Method, uri: axum::http::Uri| {
                        let served = served.clone();
                        async move {
                            if method == axum::http::Method::PATCH && uri.path() == "/workdrive/api/v1/files/FOLDER" {
                                if refused { return (axum::http::StatusCode::FORBIDDEN, axum::Json(serde_json::json!({"error":"refused"}))); }
                                served.store(true, Ordering::SeqCst);
                                return (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"data":[]})));
                            }
                            let entries = match uri.path() {
                                "/workdrive/api/v1/privatespace/ROOT/files" => serde_json::json!([{"id":"FOLDER","attributes":{"name":if served.load(Ordering::SeqCst){"new"}else{"old"},"type":"folder"}}]),
                                "/workdrive/api/v1/files/FOLDER/files" => serde_json::json!([{"id":"SUB","attributes":{"name":"sub","type":"folder"}},{"id":"CHILD","attributes":{"name":"child","type":"folder"}}]),
                                "/workdrive/api/v1/files/SUB/files" => serde_json::json!([{"id":"CHILD","attributes":{"name":"child","type":"folder"}}]),
                                "/workdrive/api/v1/files/CHILD/files" => serde_json::json!([{"id":"FILE","attributes":{"name":"keep.txt","type":"file"}}]),
                                _ => return (axum::http::StatusCode::FORBIDDEN, axum::Json(serde_json::json!({"error":"unexpected"}))),
                            };
                            (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"data":entries})))
                        }
                    }
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut p = ZohoWorkdriveProvider::new(config("com"));
                p.endpoint_override = Some(format!("http://{addr}"));
                p.test_access_token = Some("test-token".into());
                p.connected = true;
                p.privatespace_id = Some("ROOT".into());
                p.folder_cache.insert("/".into(), "ROOT".into());
                p.folder_cache.insert("/old".into(), "FOLDER".into());
                p.folder_cache.insert("/old/sub".into(), "SUB".into());
                p.current_path = if nested { "/old/sub" } else { "/old" }.into();
                p.current_folder_id = if nested { "SUB" } else { "FOLDER" }.into();
                let identity = p.current_folder_id.clone();
                let result = p.rename("/old", "/new").await;
                assert_eq!(result.is_err(), refused, "{result:?}");
                let prefix = if refused { "/old" } else { "/new" };
                let expected = if nested {
                    format!("{prefix}/sub")
                } else {
                    prefix.to_string()
                };
                assert_eq!(p.pwd().await.unwrap(), expected);
                assert_eq!(p.current_folder_id, identity);
                p.list(".").await.unwrap();
                let child = p.list("child").await.unwrap();
                assert_eq!(child[0].path, format!("{expected}/child/keep.txt"));
                if !refused {
                    assert!(!p
                        .folder_cache
                        .keys()
                        .any(|k| k == "/old" || k.starts_with("/old/")));
                }
                server.abort();
            }
        }
    }

    /// A negative name lookup must not permanently turn that name into an
    /// alias: a folder created later takes precedence, including descendants.
    #[tokio::test]
    async fn a_later_real_folder_displaces_the_legacy_alias_and_its_descendants() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let appeared = Arc::new(AtomicBool::new(false));
        let seen = appeared.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let real = seen.load(Ordering::SeqCst);
            async move {
                match uri.path() {
                    "/workdrive/api/v1/privatespace/PS/files" if real =>
                        r#"{"data":[{"id":"REAL","attributes":{"name":"PS","type":"folder"}}]}"#,
                    "/workdrive/api/v1/privatespace/PS/files" =>
                        r#"{"data":[{"id":"OLD_DOCS","attributes":{"name":"docs","type":"folder"}}]}"#,
                    "/workdrive/api/v1/files/REAL/files" =>
                        r#"{"data":[{"id":"NEW_DOCS","attributes":{"name":"docs","type":"folder"}}]}"#,
                    _ => r#"{"data":[]}"#,
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        assert_eq!(p.resolve_path("/PS/docs").await.unwrap(), "OLD_DOCS");
        p.list("/PS").await.unwrap();
        p.cd("/PS").await.unwrap();
        p.list(".").await.unwrap();
        p.cd("/").await.unwrap();
        assert!(!p.folder_cache.contains_key("/PS"));
        assert!(!p.folder_cache.contains_key("/PS/docs"));
        // A cwd explicitly entered through an alias follows later name
        // precedence, unlike an ordinary ID-bound cwd with an invalidated cache.
        p.cd("/PS").await.unwrap();
        assert!(p.current_is_legacy_alias);
        appeared.store(true, Ordering::SeqCst);
        // An absolute listing elsewhere cannot rebind cwd. Only listing
        // cwd itself refreshes its alias identity, never its logical path.
        p.list("/PS/docs").await.unwrap();
        assert_eq!(p.current_folder_id, "PS");
        assert_eq!(p.current_path, "/PS");
        let dot = p.list(".").await.unwrap();
        assert_eq!(p.current_path, "/PS");
        assert_eq!(
            dot[0].metadata.get("id").map(String::as_str),
            Some("NEW_DOCS")
        );
        assert_eq!(p.current_folder_id, "REAL");
        assert!(!p.current_is_legacy_alias);
        assert_eq!(p.list("/PS").await.unwrap()[0].name, dot[0].name);
        p.forget_folder("/PS");
        appeared.store(false, Ordering::SeqCst);
        let ordinary = p.list("").await.unwrap();
        assert_eq!(
            ordinary[0].metadata.get("id").map(String::as_str),
            Some("NEW_DOCS")
        );
        assert_eq!(
            p.current_folder_id, "REAL",
            "ordinary cwd keeps its ID after cache invalidation"
        );
        appeared.store(true, Ordering::SeqCst);
        assert_eq!(p.resolve_path("/PS/docs").await.unwrap(), "NEW_DOCS");
        assert_eq!(p.folder_cache.get("/PS").map(String::as_str), Some("REAL"));
        assert_eq!(
            p.folder_cache.get("/PS/docs").map(String::as_str),
            Some("NEW_DOCS")
        );
        assert_eq!(p.stat("/PS").await.unwrap().path, "/PS");
        server.abort();
    }

    #[tokio::test]
    async fn a_real_folder_named_like_a_discovered_id_keeps_precedence() {
        let app = axum::Router::new().fallback(axum::routing::get(|| async {
            r#"{"data":[{"id":"NAMED_FOLDER","attributes":{"name":"PS","type":"folder"}}]}"#
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.privatespace_id = Some("PS".into());
        p.connected = true;
        p.current_folder_id = "PS".into();
        assert_eq!(p.resolve_path("/PS").await.unwrap(), "NAMED_FOLDER");
        assert_eq!(p.resolve_path("/PS").await.unwrap(), "NAMED_FOLDER");
        server.abort();
    }

    /// A listing body: `(id, name, is_folder)` entries, and the cursor's
    /// `has_next` and `next` when given.
    fn listing_json(
        entries: &[(&str, &str, bool)],
        cursor: Option<(bool, Option<&str>)>,
    ) -> String {
        let data: Vec<serde_json::Value> = entries
            .iter()
            .map(|(id, name, folder)| {
                serde_json::json!({"id": id, "type": "files", "attributes": {
                    "name": name, "type": if *folder { "folder" } else { "file" }, "is_folder": folder
                }})
            })
            .collect();
        let mut body = serde_json::json!({ "data": data });
        if let Some((has_next, next)) = cursor {
            body["links"] = serde_json::json!({"cursor": {"has_next": has_next, "next": next}});
        }
        body.to_string()
    }

    type Requests = std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>;

    /// A provider over a local WorkDrive stand-in that answers a listing of
    /// folder `id` with query `query` by `answer(id, query, nth)`, `nth`
    /// counting that folder's listings from 0. Every listing is recorded.
    async fn listing_fixture(
        answer: impl Fn(&str, &str, usize) -> (u16, Vec<(&'static str, String)>, String)
            + Clone
            + Send
            + Sync
            + 'static,
    ) -> (ZohoWorkdriveProvider, Requests, tokio::task::JoinHandle<()>) {
        PLACED.with(|placed| placed.borrow_mut().clear());
        READ_BY_ID.with(|read| read.borrow_mut().clear());
        MOVE_ON_READ.with(|hook| *hook.borrow_mut() = None);
        RENAME_ON_READ.with(|hook| *hook.borrow_mut() = None);
        let requests: Requests = Default::default();
        let seen = requests.clone();
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
            let answer = answer.clone();
            let seen = seen.clone();
            async move {
                let parts: Vec<&str> = uri.path().split('/').collect();
                let id = parts.get(5).copied().unwrap_or_default().to_string();
                // A trash is a PATCH of the file's status, logged by the
                // file it went to.
                if method == axum::http::Method::PATCH {
                    seen.lock().unwrap().push((format!("PATCH {id}"), String::new()));
                    return axum::http::Response::builder()
                        .status(200)
                        .body(axum::body::Body::from(
                            serde_json::json!({ "data": { "id": id, "attributes": { "status": 51 } } })
                                .to_string(),
                        ))
                        .unwrap();
                }
                if parts.len() == 6 && parts[4] == "files" {
                    return folder_read_by_id(&id);
                }
                let query = uri.query().unwrap_or_default().to_string();
                let nth = {
                    let mut seen = seen.lock().unwrap();
                    let nth = seen.iter().filter(|(seen_id, _)| *seen_id == id).count();
                    seen.push((id.clone(), query.clone()));
                    nth
                };
                let (status, headers, body) = answer(&id, &query, nth);
                learn_placements(&id, &body);
                let mut response = axum::http::Response::builder().status(status);
                for (name, value) in headers {
                    response = response.header(name, value);
                }
                response.body(axum::body::Body::from(body)).unwrap()
            }
        },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.current_folder_id = "ROOT".into();
        provider.folder_cache.insert("/".into(), "ROOT".into());
        (provider, requests, server)
    }

    thread_local! {
        /// Where the stand-in of [`listing_fixture`] has each folder: id to
        /// (name, parent id), from its listings and [`cache_folder`]. The
        /// stand-in runs on the test's own thread.
        static PLACED: std::cell::RefCell<HashMap<String, (String, String)>> =
            std::cell::RefCell::default();
        /// The ids the stand-in was asked to read (`GET /files/{id}`), in order.
        static READ_BY_ID: std::cell::RefCell<Vec<String>> = std::cell::RefCell::default();
        /// Another client's move the stand-in makes once a folder is read:
        /// (the folder read, the folder moved, its new parent).
        static MOVE_ON_READ: std::cell::RefCell<Option<(String, String, String)>> =
            std::cell::RefCell::default();
        /// Another client's rename the stand-in makes once a folder is read:
        /// (the folder read, the folder renamed, its new name).
        static RENAME_ON_READ: std::cell::RefCell<Option<(String, String, String)>> =
            std::cell::RefCell::default();
    }

    /// The stand-in's answer to `GET /files/{id}`: the folder where it is,
    /// active, or 404.
    fn folder_read_by_id(id: &str) -> axum::http::Response<axum::body::Body> {
        READ_BY_ID.with(|read| read.borrow_mut().push(id.to_string()));
        let placed = PLACED.with(|placed| placed.borrow().get(id).cloned());
        if let Some((_, moved, to)) =
            MOVE_ON_READ.with(|hook| hook.borrow().clone().filter(|(read, _, _)| read == id))
        {
            PLACED.with(|placed| {
                if let Some(entry) = placed.borrow_mut().get_mut(&moved) {
                    entry.1 = to;
                }
            });
        }
        if let Some((_, renamed, name)) =
            RENAME_ON_READ.with(|hook| hook.borrow().clone().filter(|(read, _, _)| read == id))
        {
            PLACED.with(|placed| {
                if let Some(entry) = placed.borrow_mut().get_mut(&renamed) {
                    entry.0 = name;
                }
            });
        }
        let (status, body) = match placed {
            Some((name, parent)) => (
                200,
                serde_json::json!({ "data": { "id": id, "attributes": {
                    "name": name, "parent_id": parent, "status": 1 } } })
                .to_string(),
            ),
            None => (404, String::new()),
        };
        axum::http::Response::builder()
            .status(status)
            .body(axum::body::Body::from(body))
            .unwrap()
    }

    /// Each child a listing of `folder` shows is placed in it.
    fn learn_placements(folder: &str, body: &str) {
        let Ok(listing) = serde_json::from_str::<serde_json::Value>(body) else {
            return;
        };
        for child in listing["data"].as_array().into_iter().flatten() {
            if let (Some(id), Some(name)) =
                (child["id"].as_str(), child["attributes"]["name"].as_str())
            {
                PLACED.with(|placed| {
                    placed
                        .borrow_mut()
                        .insert(id.to_string(), (name.to_string(), folder.to_string()))
                });
            }
        }
    }

    /// Cache the folder `id` at `path` (its parent cached first, the private
    /// space `ROOT` above the first), and place it there in the stand-in.
    fn cache_folder(p: &mut ZohoWorkdriveProvider, path: &str, id: &str) {
        let root = p
            .privatespace_id
            .get_or_insert_with(|| "ROOT".into())
            .clone();
        let (above, name) = path.rsplit_once('/').unwrap();
        let parent = if above.is_empty() {
            root
        } else {
            p.folder_cache[above].clone()
        };
        PLACED.with(|placed| {
            placed
                .borrow_mut()
                .insert(id.to_string(), (name.to_string(), parent))
        });
        p.folder_cache.insert(path.to_string(), id.to_string());
    }

    /// WorkDrive's answer to `GET /files/{id}` for an active folder.
    fn folder_detail(id: &str, name: &str, parent: &str) -> String {
        serde_json::json!({ "data": { "id": id, "attributes": {
            "name": name, "parent_id": parent, "status": 1 } } })
        .to_string()
    }

    fn read_by_id() -> Vec<String> {
        READ_BY_ID.with(|read| read.borrow().clone())
    }

    fn listings_of(requests: &Requests, id: &str) -> usize {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen, _)| seen == id)
            .count()
    }

    /// A single alias search pins IDs locally, not paths in the session cache.
    /// The next operation must still prefer a real folder created afterwards.
    #[tokio::test]
    async fn an_alias_find_lists_25_children_once_and_rechecks_the_next_operation() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let appeared = Arc::new(AtomicBool::new(false));
        let served = appeared.clone();
        let children: Vec<(String, String)> = (1..=25)
            .map(|n| (format!("C{n:02}"), format!("c{n:02}")))
            .collect();
        let shown = children.clone();
        let (mut provider, requests, server) = listing_fixture(move |id, _, _| {
            let real = served.load(Ordering::SeqCst);
            let entries: Vec<(&str, &str, bool)> = match id {
                "PS" if real => vec![("REAL", "PS", true)],
                "PS" => vec![("DOCS", "docs", true)],
                "DOCS" => shown
                    .iter()
                    .map(|(id, name)| (id.as_str(), name.as_str(), true))
                    .collect(),
                "REAL" => vec![("NEW_DOCS", "docs", true)],
                "NEW_DOCS" => vec![("NEW_FILE", "new.txt", false)],
                _ => vec![],
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        provider.privatespace_id = Some("PS".into());
        provider.folder_cache.insert("/".into(), "PS".into());
        provider.current_path = "/PS/docs".into();
        provider.current_folder_id = "DOCS".into();
        provider.current_is_legacy_alias = true;

        let found =
            tokio::time::timeout(std::time::Duration::from_secs(15), provider.find(".", "*"))
                .await
                .expect("one alias find must not wait for a twentieth root listing")
                .unwrap();
        assert_eq!(found.len(), 25);
        assert!(found
            .iter()
            .all(|entry| entry.path.starts_with("/PS/docs/c")));
        assert_eq!(listings_of(&requests, "PS"), 1);
        assert_eq!(listings_of(&requests, "DOCS"), 1);
        for (id, _) in &children {
            assert_eq!(listings_of(&requests, id), 1, "{id}");
        }
        assert_eq!(provider.current_path, "/PS/docs");
        assert_eq!(provider.current_folder_id, "DOCS");
        assert!(provider.current_is_legacy_alias);
        assert!(!provider
            .folder_cache
            .keys()
            .any(|p| p == "/PS" || p.starts_with("/PS/")));

        appeared.store(true, Ordering::SeqCst);
        let fresh = provider.list(".").await.unwrap();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].path, "/PS/docs/new.txt");
        assert_eq!(provider.current_folder_id, "NEW_DOCS");
        assert!(!provider.current_is_legacy_alias);
        server.abort();
    }

    /// The alias root probe is its listing, and malformed child paths retain
    /// the shared find walk's boundary checks rather than becoming API reads.
    #[tokio::test]
    async fn an_alias_find_reuses_its_root_probe_and_refuses_outside_paths() {
        let (mut provider, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "PS" => vec![("GOOD", "good", true), ("OUTSIDE", "../outside", true)],
                "GOOD" => vec![("KEEP", "keep.txt", false)],
                _ => panic!("unexpected listing of {id}"),
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        provider.privatespace_id = Some("PS".into());
        provider.folder_cache.insert("/".into(), "PS".into());
        let found = provider.find("/PS", "*").await.unwrap();
        assert_eq!(
            found.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            ["/PS/good", "/PS/good/keep.txt"]
        );
        assert_eq!(listings_of(&requests, "PS"), 1);
        assert_eq!(listings_of(&requests, "GOOD"), 1);
        assert_eq!(listings_of(&requests, "OUTSIDE"), 0);
        server.abort();
    }

    /// Keep the existing typed-error contract: 404 children are skipped, but
    /// Zoho maps 403 to Other so the shared walk aborts. Root failures always
    /// abort; none of these cases re-resolves a child by name.
    #[tokio::test]
    async fn an_alias_find_keeps_the_shared_walk_error_contract() {
        for (root_status, child_status, succeeds) in [
            (200, 403, false),
            (200, 404, true),
            (403, 200, false),
            (200, 500, false),
        ] {
            let (mut provider, requests, server) = listing_fixture(move |id, _, _| {
                let (status, entries) = match id {
                    "PS" => (200, vec![("DOCS", "docs", true)]),
                    "DOCS" => (
                        root_status,
                        vec![("BAD", "bad", true), ("KEEP", "keep.txt", false)],
                    ),
                    "BAD" => (child_status, vec![]),
                    _ => panic!("unexpected listing of {id}"),
                };
                (status, vec![], listing_json(&entries, Some((false, None))))
            })
            .await;
            provider.privatespace_id = Some("PS".into());
            provider.folder_cache.insert("/".into(), "PS".into());
            provider.retry.max_retries = 0;
            let result = provider.find("/PS/docs", "*").await;
            assert_eq!(
                result.is_ok(),
                succeeds,
                "root {root_status}, child {child_status}: {result:?}"
            );
            if let Ok(found) = result {
                assert!(found.iter().any(|e| e.name == "keep.txt"));
            }
            assert_eq!(listings_of(&requests, "PS"), 1);
            assert_eq!(listings_of(&requests, "DOCS"), 1);
            assert!(!provider.folder_cache.contains_key("/PS"));
            server.abort();
        }
    }

    #[tokio::test]
    async fn an_alias_find_leaves_an_ordinary_current_folder_identity_untouched() {
        let (mut provider, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "PS" => vec![("DOCS", "docs", true)],
                "DOCS" => vec![("REMOTE", "remote.txt", false)],
                "ORDINARY" => vec![("HERE", "here.txt", false)],
                _ => panic!("unexpected listing of {id}"),
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        provider.privatespace_id = Some("PS".into());
        provider.folder_cache.insert("/".into(), "PS".into());
        provider.current_path = "/ordinary".into();
        provider.current_folder_id = "ORDINARY".into();
        provider.current_is_legacy_alias = false;
        let found = provider.find("/PS/docs", "remote").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(provider.current_folder_id, "ORDINARY");
        assert_eq!(provider.current_path, "/ordinary");
        assert!(!provider.current_is_legacy_alias);
        let here = provider.list(".").await.unwrap();
        assert_eq!(here[0].name, "here.txt");
        assert_eq!(listings_of(&requests, "ORDINARY"), 1);
        server.abort();
    }

    /// A tree walk lists every folder once. It listed a folder again before
    /// each of its subfolders, and WorkDrive refuses the 20th listing of one
    /// folder within a minute: a folder with 25 subfolders stopped the walk.
    #[tokio::test]
    async fn a_walk_lists_each_folder_once() {
        let children: Vec<(String, String)> = (1..=25)
            .map(|n| (format!("C{n:02}"), format!("c{n:02}")))
            .collect();
        let listed = children.clone();
        let (mut provider, requests, server) = listing_fixture(move |id, _, _| {
            let body = if id == "TOP" {
                let entries: Vec<(&str, &str, bool)> = listed
                    .iter()
                    .map(|(id, name)| (id.as_str(), name.as_str(), true))
                    .collect();
                listing_json(&entries, Some((false, None)))
            } else {
                listing_json(&[], Some((false, None)))
            };
            (200, vec![], body)
        })
        .await;
        cache_folder(&mut provider, "/top", "TOP");

        let top = provider.list("/top").await.unwrap();
        assert_eq!(top.len(), 25);
        for (_, name) in &children {
            provider.list(&format!("/top/{name}")).await.unwrap();
        }
        server.abort();

        assert_eq!(listings_of(&requests, "TOP"), 1);
        for (id, _) in &children {
            assert_eq!(listings_of(&requests, id), 1, "{id}");
        }
    }

    /// A listing is what the folder holds now. A child cached under a name it
    /// shows for another folder, or for none, is forgotten with what was
    /// cached below it; a name shown twice is not cached, so the first match
    /// is still looked up the way `resolve_path` looks it up.
    #[test]
    fn a_listing_replaces_what_was_cached_for_the_folders_children() {
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        for (path, id) in [
            ("/", "ROOT"),
            ("/moved", "OLD"),
            ("/moved/x", "OLD_X"),
            ("/kept", "KEPT"),
            ("/kept/y", "KEPT_Y"),
            ("/gone", "GONE"),
            ("/gone/z", "GONE_Z"),
            ("/twice", "TWICE"),
            ("/elsewhere/deep", "DEEP"),
        ] {
            p.folder_cache.insert(path.to_string(), id.to_string());
        }
        let entry = |id: &str, name: &str, is_dir: bool| {
            let mut entry = RemoteEntry::directory(name.to_string(), format!("/{name}"));
            entry.is_dir = is_dir;
            entry.metadata.insert("id".to_string(), id.to_string());
            entry
        };
        let listing = [
            entry("NEW", "moved", true),
            entry("KEPT", "kept", true),
            entry("TWICE_1", "twice", true),
            entry("TWICE_2", "twice", false),
            entry("FILE", "plain.txt", false),
            entry("FRESH", "fresh", true),
        ];
        p.remember_listed_folders("/", &listing);

        let cached = |p: &ZohoWorkdriveProvider, path: &str| p.folder_cache.get(path).cloned();
        assert_eq!(cached(&p, "/").as_deref(), Some("ROOT"));
        assert_eq!(cached(&p, "/moved").as_deref(), Some("NEW"));
        assert_eq!(cached(&p, "/moved/x"), None);
        assert_eq!(cached(&p, "/kept").as_deref(), Some("KEPT"));
        assert_eq!(cached(&p, "/kept/y").as_deref(), Some("KEPT_Y"));
        assert_eq!(cached(&p, "/gone"), None);
        assert_eq!(cached(&p, "/gone/z"), None);
        assert_eq!(cached(&p, "/twice"), None);
        assert_eq!(cached(&p, "/plain.txt"), None);
        assert_eq!(cached(&p, "/fresh").as_deref(), Some("FRESH"));
        assert_eq!(cached(&p, "/elsewhere/deep").as_deref(), Some("DEEP"));
    }

    /// A relative listing caches under the path `resolve_path` resolves.
    #[tokio::test]
    async fn a_relative_listing_caches_under_the_absolute_path() {
        let (mut provider, requests, server) = listing_fixture(|id, _, _| {
            let body = match id {
                "SUB" => listing_json(&[("LEAF", "leaf", true)], Some((false, None))),
                _ => listing_json(&[], Some((false, None))),
            };
            (200, vec![], body)
        })
        .await;
        cache_folder(&mut provider, "/docs", "DOCS");
        cache_folder(&mut provider, "/docs/sub", "SUB");
        provider.current_folder_id = "DOCS".into();
        provider.current_path = "/docs".into();

        provider.list("sub").await.unwrap();
        provider.list("/docs/sub/leaf").await.unwrap();
        server.abort();

        assert_eq!(
            provider
                .folder_cache
                .get("/docs/sub/leaf")
                .map(String::as_str),
            Some("LEAF")
        );
        assert_eq!(listings_of(&requests, "SUB"), 1);
        assert_eq!(listings_of(&requests, "LEAF"), 1);
    }

    /// A listing asks for 1000 entries a page and follows the cursor until
    /// the answer says no page follows.
    #[tokio::test]
    async fn a_listing_follows_the_cursor_to_its_last_page() {
        let (mut provider, requests, server) = listing_fixture(|_, query, _| {
            let body = if query.contains("page%5Bnext%5D=0") {
                listing_json(
                    &[("A", "a", false), ("B", "b", false)],
                    Some((
                        true,
                        Some("https://workdrive.example/api/v1/files/TOP/files?page%5Blimit%5D=1000&page%5Bnext%5D=c%2B1%3D"),
                    )),
                )
            } else if query.contains("page%5Bnext%5D=c%2B1%3D") {
                listing_json(&[("C", "c", false)], Some((false, None)))
            } else {
                "unexpected".to_string()
            };
            (200, vec![], body)
        })
        .await;
        cache_folder(&mut provider, "/top", "TOP");

        let names: Vec<String> = provider
            .list("/top")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        server.abort();

        assert_eq!(names, ["a", "b", "c"]);
        let queries: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, q)| q.clone())
            .collect();
        assert_eq!(queries.len(), 2);
        assert!(
            queries.iter().all(|q| q.contains("page%5Blimit%5D=1000")),
            "{queries:?}"
        );
    }

    /// The end of a listing: the cursor's word when there is one, a short page
    /// when there is none. A full page without a cursor, or a cursor that says
    /// more follows without saying where, is an error, never the end.
    #[test]
    fn a_listing_ends_only_where_the_answer_says_it_does() {
        let cursor = |has_next: bool, next: Option<&str>| PageLinks {
            cursor: Some(PageCursor {
                has_next: Some(has_next),
                next: next.map(str::to_string),
            }),
        };
        let unsaid = |next: Option<&str>| PageLinks {
            cursor: Some(PageCursor {
                has_next: None,
                next: next.map(str::to_string),
            }),
        };
        let next = "https://x/api/v1/files/ID/files?page%5Blimit%5D=1000&page%5Bnext%5D=k%2F2";
        assert_eq!(
            next_page_cursor(Some(&cursor(true, Some(next))), 3),
            Ok(Some("k/2".to_string()))
        );
        assert_eq!(
            next_page_cursor(Some(&cursor(false, Some(next))), 3),
            Ok(None)
        );
        assert_eq!(
            next_page_cursor(Some(&cursor(true, Some(next))), 0),
            Ok(Some("k/2".to_string()))
        );
        assert_eq!(next_page_cursor(None, 0), Ok(None));
        assert!(next_page_cursor(Some(&cursor(true, None)), 3).is_err());
        let empty = "https://x/api/v1/files/ID/files?page%5Blimit%5D=1000&page%5Bnext%5D=";
        assert!(next_page_cursor(Some(&cursor(true, Some(empty))), 3).is_err());
        assert!(next_page_cursor(Some(&cursor(true, Some("not a url"))), 3).is_err());
        assert_eq!(next_page_cursor(None, LIST_PAGE_LIMIT - 1), Ok(None));
        assert_eq!(
            next_page_cursor(Some(&PageLinks { cursor: None }), 5),
            Ok(None)
        );
        assert!(next_page_cursor(None, LIST_PAGE_LIMIT).is_err());
        // A next page named without `has_next` is no end, whatever the
        // count; a cursor that names nothing at all is no cursor.
        for count in [0, 3, LIST_PAGE_LIMIT] {
            assert!(
                next_page_cursor(Some(&unsaid(Some(next))), count).is_err(),
                "{count}"
            );
        }
        assert_eq!(next_page_cursor(Some(&unsaid(None)), 3), Ok(None));
        assert!(next_page_cursor(Some(&unsaid(None)), LIST_PAGE_LIMIT).is_err());
        let parsed: PageLinks =
            serde_json::from_str(&format!(r#"{{"cursor":{{"next":"{next}"}}}}"#)).unwrap();
        assert!(next_page_cursor(Some(&parsed), 3).is_err());
    }

    /// A page that names an earlier page as the next, itself or the first,
    /// ends the listing with an error instead of listing forever.
    #[tokio::test]
    async fn a_listing_whose_next_page_was_already_listed_is_an_error() {
        let next = |id: &str, cursor: &str| {
            format!("https://workdrive.example/api/v1/files/{id}/files?page%5Blimit%5D=1000&page%5Bnext%5D={cursor}")
        };
        let (mut provider, requests, server) = listing_fixture(move |id, query, _| {
            let first = query.ends_with("page%5Bnext%5D=0");
            let body = match (id, first) {
                ("SELF", true) => {
                    listing_json(&[("A", "a", false)], Some((true, Some(&next(id, "s")))))
                }
                ("SELF", false) => {
                    listing_json(&[("B", "b", false)], Some((true, Some(&next(id, "s")))))
                }
                (_, true) => listing_json(&[("C", "c", false)], Some((true, Some(&next(id, "t"))))),
                (_, false) => {
                    listing_json(&[("D", "d", false)], Some((true, Some(&next(id, "0")))))
                }
            };
            (200, vec![], body)
        })
        .await;
        cache_folder(&mut provider, "/self", "SELF");
        cache_folder(&mut provider, "/back", "BACK");
        let limit = std::time::Duration::from_secs(10);

        for path in ["/self", "/back"] {
            let listed = tokio::time::timeout(limit, provider.list(path))
                .await
                .expect("the listing ended");
            let error = listed.unwrap_err().to_string();
            assert!(
                error.contains("already listed as the next"),
                "{path}: {error}"
            );
        }
        server.abort();
        assert_eq!(listings_of(&requests, "SELF"), 2);
        assert_eq!(listings_of(&requests, "BACK"), 2);
    }

    /// A listing that answers success with an empty body is asked for once
    /// more. Read as text and parsed, it failed as `Parse files error: EOF
    /// while parsing a value at line 1 column 0`.
    #[tokio::test]
    async fn an_empty_listing_body_is_asked_for_once_more() {
        let (mut provider, requests, server) = listing_fixture(|_, _, nth| {
            let body = if nth == 0 {
                String::new()
            } else {
                listing_json(&[("A", "a", false)], Some((false, None)))
            };
            (200, vec![], body)
        })
        .await;
        cache_folder(&mut provider, "/top", "TOP");
        let listed = provider.list("/top").await;
        server.abort();
        assert_eq!(listed.unwrap().len(), 1);
        assert_eq!(listings_of(&requests, "TOP"), 2);
    }

    #[tokio::test]
    async fn a_listing_body_empty_twice_is_an_error_that_says_so() {
        let (mut provider, requests, server) =
            listing_fixture(|_, _, _| (200, vec![], String::new())).await;
        cache_folder(&mut provider, "/top", "TOP");
        let listed = provider.list("/top").await;
        server.abort();
        let error = listed.unwrap_err().to_string();
        assert!(error.contains("empty body, twice"), "{error}");
        assert!(!error.contains("EOF"), "{error}");
        assert_eq!(listings_of(&requests, "TOP"), 2);
    }

    /// A server that writes `answer(request line)` on each connection and
    /// closes it, so an answer can break off; it counts the connections.
    async fn raw_fixture(
        answer: fn(&str) -> Vec<u8>,
    ) -> (
        ZohoWorkdriveProvider,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepted.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = vec![0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).to_string();
                let line = request.lines().next().unwrap_or_default().to_string();
                let _ = socket.write_all(&answer(&line)).await;
                let _ = socket.shutdown().await;
            }
        });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        // This fixture models a real private root, not a synthetic team root.
        provider.privatespace_id = Some("ROOT".into());
        provider.folder_cache.insert("/".into(), "ROOT".into());
        (provider, accepted, server)
    }

    /// The head of an answer that promises 100 bytes and sends 9.
    fn broken_answer() -> Vec<u8> {
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"data\":[".to_vec()
    }

    /// A listing whose answer breaks off halfway is asked for once more, then
    /// fails saying the body broke off.
    #[tokio::test]
    async fn a_listing_body_that_breaks_off_twice_is_an_error_that_says_so() {
        let (mut provider, accepted, server) = raw_fixture(|_| broken_answer()).await;
        // The current folder, listed by its id: no lookup comes first.
        provider.current_folder_id = "TOP".into();
        provider.current_path = "/top".into();
        let listed = provider.list(".").await;
        server.abort();
        let error = listed.unwrap_err().to_string();
        assert!(
            error.contains("broke off before its body was read, twice"),
            "{error}"
        );
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The same for the other answers read for their content, here the
    /// versions of a file: a body that breaks off is said to, where it was
    /// parsed as empty text and failed as `EOF while parsing a value`.
    #[tokio::test]
    async fn a_versions_body_that_breaks_off_is_an_error_that_says_so() {
        let (mut provider, _, server) = raw_fixture(|line| {
            if line.contains("/versions") {
                return broken_answer();
            }
            let body = listing_json(&[("F", "f.txt", false)], Some((false, None)));
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let versions = provider.list_versions("/f.txt").await;
        server.abort();
        let error = versions.unwrap_err().to_string();
        assert!(
            error.contains("List versions failed: the answer broke off before its body was read"),
            "{error}"
        );
    }

    /// A 429 is sent again once its Retry-After has passed, and a second
    /// later: measured, a listing sent when the Retry-After had reached 0
    /// was refused again.
    #[tokio::test]
    async fn a_refused_listing_is_sent_again_a_second_after_its_retry_after() {
        let (mut provider, requests, server) = listing_fixture(|_, _, nth| {
            if nth == 0 {
                (
                    429,
                    vec![("retry-after", "0".to_string())],
                    r#"{"errors":[{"id":"F7008","title":"Request rate limit exceeded. Please retry again later."}]}"#.to_string(),
                )
            } else {
                (200, vec![], listing_json(&[("A", "a", false)], Some((false, None))))
            }
        })
        .await;
        cache_folder(&mut provider, "/top", "TOP");
        let started = std::time::Instant::now();
        let listed = provider.list("/top").await;
        let waited = started.elapsed();
        server.abort();
        assert_eq!(listed.unwrap().len(), 1);
        assert_eq!(listings_of(&requests, "TOP"), 2);
        assert!(waited >= RETRY_AFTER_MARGIN, "{waited:?}");
    }

    /// A listing answered with a 5xx is sent again: reading a folder twice
    /// changes nothing.
    #[tokio::test]
    async fn a_listing_answered_503_is_sent_again() {
        let (mut provider, requests, server) = listing_fixture(|_, _, nth| {
            if nth == 0 {
                (503, vec![("retry-after", "0".to_string())], String::new())
            } else {
                (
                    200,
                    vec![],
                    listing_json(&[("A", "a", false)], Some((false, None))),
                )
            }
        })
        .await;
        cache_folder(&mut provider, "/top", "TOP");
        let listed = provider.list("/top").await;
        server.abort();
        assert_eq!(listed.unwrap().len(), 1);
        assert_eq!(listings_of(&requests, "TOP"), 2);
    }

    #[test]
    fn a_rate_refusal_waits_what_zoho_asks_and_a_second_or_a_minute() {
        use std::time::Duration;
        let config = HttpRetryConfig::default();
        let too_many = reqwest::StatusCode::TOO_MANY_REQUESTS;
        let unavailable = reqwest::StatusCode::SERVICE_UNAVAILABLE;
        assert_eq!(
            zoho_retry_wait(too_many, Some(Duration::from_secs(600)), 0, &config),
            Duration::from_secs(601)
        );
        assert_eq!(
            zoho_retry_wait(too_many, Some(Duration::ZERO), 2, &config),
            Duration::from_secs(1)
        );
        assert_eq!(
            zoho_retry_wait(too_many, None, 0, &config),
            Duration::from_secs(61)
        );
        assert_eq!(
            zoho_retry_wait(unavailable, Some(Duration::from_secs(5)), 0, &config),
            Duration::from_secs(5)
        );
        let backoff = zoho_retry_wait(unavailable, None, 0, &config);
        assert!(backoff < Duration::from_secs(2), "{backoff:?}");
    }

    /// WorkDrive's Retry-After is read in whole seconds past the shared
    /// parser's 300 s, up to [`RETRY_AFTER_CAP`].
    #[test]
    fn a_retry_after_of_ten_minutes_is_read_as_ten_minutes() {
        use std::time::Duration;
        let with = |value: &str| -> reqwest::Response {
            http::Response::builder()
                .status(429)
                .header("Retry-After", value)
                .body(reqwest::Body::from(""))
                .unwrap()
                .into()
        };
        assert_eq!(
            zoho_retry_after(&with("600")),
            Some(Duration::from_secs(600))
        );
        assert_eq!(zoho_retry_after(&with(" 7 ")), Some(Duration::from_secs(7)));
        assert_eq!(zoho_retry_after(&with("100000")), Some(RETRY_AFTER_CAP));
        assert_eq!(zoho_retry_after(&with("soon")), None);
        let none: reqwest::Response = http::Response::builder()
            .status(429)
            .body(reqwest::Body::from(""))
            .unwrap()
            .into();
        assert_eq!(zoho_retry_after(&none), None);
    }

    /// At most 19 listings of one folder in any 61 s: the 20th waits until
    /// the first leaves the window. Other folders do not wait for it.
    #[test]
    fn the_twentieth_listing_of_a_folder_waits_for_the_window() {
        use std::time::Duration;
        let listings = FolderListings::new(FOLDER_LISTINGS_PER_WINDOW, FOLDER_LISTING_WINDOW);
        let start = tokio::time::Instant::now();
        for _ in 0..19 {
            assert_eq!(listings.reserve("F", start), None);
        }
        assert_eq!(listings.reserve("F", start), Some(Duration::from_secs(61)));
        assert_eq!(listings.reserve("G", start), None);
        assert_eq!(
            listings.reserve("F", start + Duration::from_secs(30)),
            Some(Duration::from_secs(31))
        );

        // The first 19 leave the window together, so the next goes at once.
        assert_eq!(listings.reserve("F", start + Duration::from_secs(61)), None);
    }

    /// A listing takes its folder's turn: past the folder's limit it waits
    /// for the window and is not sent, while a listing of another folder
    /// goes out at once.
    #[tokio::test]
    async fn a_listing_past_its_folders_limit_waits_and_others_do_not() {
        use std::time::Duration;
        let (mut provider, requests, server) =
            listing_fixture(|_, _, _| (200, vec![], listing_json(&[], Some((false, None))))).await;
        let mut pace = ZohoPace::new();
        pace.listings = FolderListings::new(1, Duration::from_secs(60));
        provider.pace = std::sync::Arc::new(pace);
        cache_folder(&mut provider, "/top", "TOP");
        cache_folder(&mut provider, "/other", "OTHER");

        provider.list("/top").await.unwrap();
        let again = tokio::time::timeout(Duration::from_millis(500), provider.list("/top")).await;
        assert!(again.is_err(), "the second listing of /top did not wait");
        let other = tokio::time::timeout(Duration::from_secs(10), provider.list("/other")).await;
        server.abort();

        other
            .expect("the listing of /other waited for /top")
            .unwrap();
        assert_eq!(listings_of(&requests, "TOP"), 1);
        assert_eq!(listings_of(&requests, "OTHER"), 1);
    }

    /// Requests reach WorkDrive at the account's pace, a sixth of a second
    /// apart, and a folder's window counts its listings as they were sent: a
    /// listing that took its turn and then waited for the pace would let the
    /// next one in early. Measured on the requests the server receives.
    #[tokio::test]
    async fn sends_keep_the_account_pace_and_the_folder_window() {
        use std::time::{Duration, Instant};
        let arrivals: std::sync::Arc<std::sync::Mutex<Vec<Instant>>> = Default::default();
        let seen = arrivals.clone();
        let (mut provider, _, server) = listing_fixture(move |_, _, _| {
            seen.lock().unwrap().push(Instant::now());
            (200, vec![], listing_json(&[], Some((false, None))))
        })
        .await;
        cache_folder(&mut provider, "/a", "A");
        cache_folder(&mut provider, "/b", "B");
        provider.list("/a").await.unwrap();
        provider.list("/b").await.unwrap();

        // Half a second a request, one listing of a folder in 600 ms, and a
        // turn of the pace already taken: the first listing waits for the
        // pace before it goes out.
        provider.pace = std::sync::Arc::new(ZohoPace {
            calls: super::super::tpslimit::TpsLimiter::new(2.0, 1.0),
            listings: FolderListings::new(1, Duration::from_millis(600)),
        });
        provider.auth_header().await.unwrap();
        provider.list("/a").await.unwrap();
        provider.list("/a").await.unwrap();
        server.abort();

        let arrivals = arrivals.lock().unwrap();
        assert_eq!(arrivals.len(), 4);
        let pace = arrivals[1] - arrivals[0];
        assert!(pace >= Duration::from_millis(150), "{pace:?}");
        let window = arrivals[3] - arrivals[2];
        assert!(window >= Duration::from_millis(600), "{window:?}");
    }

    /// WorkDrive URL-decodes an upload's `filename`, so the field carries the
    /// name encoded and every name decodes back to itself. Sent as it was,
    /// `a+b.txt` was stored as `a b.txt`, over the file of that name.
    #[test]
    fn an_upload_name_decodes_back_to_itself() {
        for name in [
            "a+b.txt",
            "a%20b.txt",
            "a%2Bb.txt",
            "100% done.txt",
            "a b.txt",
            "a&b=c;d.txt",
            "été ☁.txt",
        ] {
            let field = format!("filename={}", upload_filename_field(name));
            let decoded: Vec<(String, String)> = url::form_urlencoded::parse(field.as_bytes())
                .into_owned()
                .collect();
            assert_eq!(
                decoded,
                [("filename".to_string(), name.to_string())],
                "{name}"
            );
        }
    }

    /// The single-request upload sends the encoded name in `filename`.
    #[tokio::test]
    async fn the_upload_request_carries_the_encoded_name() {
        let bodies: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>> = Default::default();
        let seen = bodies.clone();
        let app =
            axum::Router::new().fallback(axum::routing::post(move |body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(body.to_vec());
                    "{}"
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("payload.txt");
        std::fs::write(&local, b"a+b").unwrap();
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.folder_cache.insert("/".into(), "ROOT".into());
        provider
            .upload(local.to_str().unwrap(), "/a+b.txt", None)
            .await
            .unwrap();
        server.abort();
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        let body = String::from_utf8_lossy(&bodies[0]);
        assert!(
            body.contains("name=\"filename\"\r\n\r\na%2Bb.txt\r\n"),
            "{body}"
        );
    }

    /// WorkDrive's rename and move have no documented overwrite, so there is no
    /// one-step replace. The answer is no, so the callers that need one (CLI
    /// `edit`, MCP `remote_edit`, the crypt marker paths) refuse before they
    /// write.
    #[tokio::test]
    async fn zoho_does_not_claim_an_atomic_replace() {
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        assert!(!p.supports_atomic_replace().await.unwrap());
        assert!(!p.replace_sets_aside());
    }

    /// After `cd /docs`: `/x` and `x` name different folders, `/x` the
    /// root's and `x` the current one's, and a longer path follows the same
    /// rule. Resolved from the cache, each folder on the way read back by id
    /// once, and nothing listed.
    #[tokio::test]
    async fn absolute_paths_resolve_from_the_root_and_relative_ones_from_the_current_folder() {
        let (mut p, requests, server) = listing_fixture(|id, _, _| panic!("listed {id}")).await;
        for (path, id) in [
            ("/docs", "DOCS"),
            ("/docs/sub", "DOCS_SUB"),
            ("/sub", "ROOT_SUB"),
        ] {
            cache_folder(&mut p, path, id);
        }
        p.current_folder_id = "DOCS".to_string();
        p.current_path = "/docs".to_string();

        assert_eq!(p.parent_folder_id(true, "").await.unwrap(), "ROOT");
        assert_eq!(p.parent_folder_id(false, "").await.unwrap(), "DOCS");
        assert_eq!(p.parent_folder_id(true, "sub").await.unwrap(), "ROOT_SUB");
        assert_eq!(p.parent_folder_id(false, "sub").await.unwrap(), "DOCS_SUB");
        server.abort();
        assert_eq!(read_by_id(), ["ROOT_SUB", "DOCS", "DOCS_SUB", "DOCS"]);
        assert!(requests.lock().unwrap().is_empty());
    }

    /// Upload `file` to a local fixture that answers `status` and `body` on
    /// both upload routes; returns the outcome and every progress update.
    async fn upload_against_fixture(
        file: &std::path::Path,
        remote: &str,
        status: u16,
        body: &str,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, Route};
        let (base, server) = serve(vec![
            Route::post("/workdrive/api/v1/upload", status, body),
            Route::post("/workdrive-api/v1/stream/upload", status, body),
        ])
        .await;
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(base);
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.to_str().unwrap(), remote, Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// A 429 must not replenish retries already spent on failed connects.
    #[tokio::test]
    async fn paced_upload_shared_retry_budget_bounds_mixed_refusals() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        struct RefusedResolution;
        impl reqwest::dns::Resolve for RefusedResolution {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "fixture before connect",
                    )
                    .into())
                })
            }
        }
        let sends = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&sends);
        let app =
            axum::Router::new().fallback(axum::routing::post(move |_body: axum::body::Bytes| {
                seen.fetch_add(1, Ordering::SeqCst);
                async {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "0")],
                        "refused",
                    )
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.test_access_token = Some("fixture".into());
        let refused = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(RefusedResolution))
            .build()
            .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let builds = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&builds);
        let retry = HttpRetryConfig {
            max_retries: 3,
            base_delay_ms: 0,
            max_delay_ms: 0,
            ..HttpRetryConfig::default()
        };
        let response = provider
            .send_paced_upload(
                move |auth| {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let request = if n.is_multiple_of(2) {
                        refused.post("http://refused.invalid/upload")
                    } else {
                        client.post(&url)
                    };
                    std::future::ready(Ok(request.header(AUTHORIZATION, auth).body("payload")))
                },
                &retry,
            )
            .await
            .unwrap();
        server.abort();
        assert_eq!(response.status().as_u16(), 429);
        assert_eq!(
            builds.load(Ordering::SeqCst),
            4,
            "one initial attempt and three retries total"
        );
        assert_eq!(
            sends.load(Ordering::SeqCst),
            2,
            "the two failed connects consumed the other attempts"
        );
    }

    #[tokio::test]
    async fn both_upload_routes_keep_the_open_file_after_path_replacement() {
        for stream in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("f.bin");
            let original = b"original-bytes";
            std::fs::write(&path, original).unwrap();
            let body =
                r#"{"data":[{"attributes":{"file_name":"f.bin"},"type":"files"}]}"#.to_string();
            let (base, received, server) =
                super::super::upload_cursor::replacement_fixture::serve(&path, body).await;
            let mut provider = ZohoWorkdriveProvider::new(config("com"));
            provider.endpoint_override = Some(base);
            provider.test_access_token = Some("fixture".into());
            provider.connected = true;
            let outcome = if stream {
                let file = tokio::fs::File::open(&path).await.unwrap();
                let cursor =
                    super::super::upload_cursor::SharedUploadCursor::from_tokio(file).await;
                let progress =
                    super::super::upload_progress::UploadProgress::new(None, original.len() as u64);
                provider
                    .stream_upload(
                        "fixture",
                        "ROOT",
                        "f.bin",
                        original.len() as u64,
                        &cursor,
                        &progress,
                    )
                    .await
            } else {
                provider
                    .upload(path.to_str().unwrap(), "/f.bin", None)
                    .await
            };
            server.abort();
            let bodies = received.lock().unwrap();
            assert_eq!(bodies.len(), 2);
            for body in bodies.iter() {
                assert!(
                    body.windows(original.len())
                        .any(|window| window == original),
                    "stream={stream}"
                );
                assert!(
                    !body
                        .windows(original.len())
                        .any(|window| window.iter().all(|b| *b == b'X')),
                    "stream={stream}"
                );
            }
            outcome.expect("retry must send the original open file");
        }
    }

    /// `POST /upload`, the single-request route: the file goes out in the
    /// reader's chunks and the bar follows them. Before this, the callback ran
    /// once, `(total, total)`, after the response.
    #[tokio::test]
    async fn single_request_upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), vec![3u8; 300 * 1024]).unwrap();
        let (outcome, updates) =
            upload_against_fixture(file.path(), "/small.bin", 200, r#"{"data":[]}"#).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) =
            upload_against_fixture(file.path(), "/small.bin", 500, r#"{"errors":[]}"#).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    /// The stream route above 250 MB (#933), on a sparse file (no disk blocks,
    /// read as zeros). 100 percent waits for the answer that lists the file:
    /// a success status without it is a failed upload and must not show a
    /// completed one.
    #[tokio::test]
    async fn stream_upload_over_250_mb_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let size = ZOHO_SINGLE_UPLOAD_MAX_BYTES + 1;
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(size).unwrap();
        let (outcome, updates) = upload_against_fixture(
            file.path(),
            "/big.bin",
            200,
            r#"{"data":[{"attributes":{"file_name":"big.bin"},"type":"files"}]}"#,
        )
        .await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_real_progress(&updates, size, true);

        let (outcome, updates) =
            upload_against_fixture(file.path(), "/big.bin", 200, r#"{"data":[]}"#).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, size, false);
    }

    /// A WorkDrive double whose root `ROOT` holds the folder `a` (`A`):
    /// listings answer that, every PATCH succeeds. Returns a provider on it
    /// whose cache maps `/` to `ROOT`, `/a` to `A` and `/a/sub` to `SUB`.
    async fn provider_with_cached_folder_a() -> ZohoWorkdriveProvider {
        use crate::providers::upload_progress::fixture::{serve, Route};
        let listing = r#"{"data":[{"id":"A","attributes":{"name":"a","type":"folder"}}]}"#;
        let (base, _server) = serve(vec![
            Route::get("/workdrive/api/v1/privatespace/ROOT/files", 200, listing),
            Route::get("/workdrive/api/v1/files/A/files", 200, r#"{"data":[]}"#),
            Route::get(
                "/workdrive/api/v1/files/A",
                200,
                folder_detail("A", "a", "ROOT"),
            ),
            Route {
                method: axum::http::Method::PATCH,
                path: "/workdrive/api/v1/files/A",
                status: 200,
                body: "{}".to_string(),
                busy_first: false,
            },
        ])
        .await;
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(base);
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        // This fixture models a real private root, not a synthetic team root.
        provider.privatespace_id = Some("ROOT".into());
        for (path, id) in [("/", "ROOT"), ("/a", "A"), ("/a/sub", "SUB"), ("/ab", "AB")] {
            provider
                .folder_cache
                .insert(path.to_string(), id.to_string());
        }
        provider.current_folder_id = "ROOT".to_string();
        provider
    }

    /// `mkdir` does not say it is idempotent. A name the parent already holds
    /// is AlreadyExists, and the create request is not sent.
    #[tokio::test]
    async fn mkdir_refuses_a_name_the_parent_already_holds() {
        use std::sync::{Arc, Mutex};
        let posts = Arc::new(Mutex::new(0u32));
        let seen = Arc::clone(&posts);
        let listing = r#"{"data":[{"id":"A","attributes":{"name":"taken","type":"folder"}}]}"#;
        let app = axum::Router::new()
            .route(
                "/workdrive/api/v1/privatespace/ROOT/files",
                axum::routing::get(move || async move { listing }),
            )
            .route(
                "/workdrive/api/v1/files",
                axum::routing::post(move || {
                    let seen = Arc::clone(&seen);
                    async move {
                        *seen.lock().unwrap() += 1;
                        (
                            axum::http::StatusCode::CREATED,
                            r#"{"data":{"id":"N","attributes":{"name":"fresh"}}}"#,
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        // This fixture models a real private root, not a synthetic team root.
        provider.privatespace_id = Some("ROOT".into());
        provider
            .folder_cache
            .insert("/".to_string(), "ROOT".to_string());
        provider.current_folder_id = "ROOT".to_string();

        let err = provider.mkdir("/taken").await.unwrap_err();
        assert!(matches!(err, ProviderError::AlreadyExists(_)), "{err:?}");
        assert_eq!(*posts.lock().unwrap(), 0, "an existing name is not created");

        provider.mkdir("/fresh").await.expect("a free name");
        assert_eq!(*posts.lock().unwrap(), 1);
    }

    /// A provider over a WorkDrive stand-in for `mkdir` in the root: the
    /// `nth` listing of the root answers `listing(nth)` and the `nth` create
    /// the status `create(nth)`. Both are counted.
    async fn mkdir_fixture(
        listing: fn(usize) -> String,
        create: fn(usize) -> u16,
    ) -> (
        ZohoWorkdriveProvider,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let listings = Arc::new(AtomicUsize::new(0));
        let creates = Arc::new(AtomicUsize::new(0));
        let (listed, created) = (listings.clone(), creates.clone());
        let app = axum::Router::new()
            .route(
                "/workdrive/api/v1/privatespace/ROOT/files",
                axum::routing::get(move || {
                    let nth = listed.fetch_add(1, Ordering::SeqCst);
                    async move { listing(nth) }
                }),
            )
            .route(
                "/workdrive/api/v1/files",
                axum::routing::post(move || {
                    let nth = created.fetch_add(1, Ordering::SeqCst);
                    async move {
                        let status = axum::http::StatusCode::from_u16(create(nth)).unwrap();
                        (
                            status,
                            r#"{"data":{"id":"N","attributes":{"name":"fresh"}}}"#,
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        // This fixture models a real private root, not a synthetic team root.
        provider.privatespace_id = Some("ROOT".into());
        provider.folder_cache.insert("/".into(), "ROOT".into());
        provider.current_folder_id = "ROOT".into();
        provider.retry = HttpRetryConfig {
            base_delay_ms: 1,
            max_delay_ms: 5,
            ..HttpRetryConfig::default()
        };
        (provider, listings, creates, server)
    }

    /// A 5xx to a create can come after the folder was made, so the folder is
    /// looked for before the create is sent again: found, it is not made a
    /// second time; not found, the create goes again; a file of that name is
    /// AlreadyExists. It is looked for after the last 5xx too, before the
    /// create is said to have failed.
    #[tokio::test]
    async fn a_create_answered_with_a_5xx_is_looked_for_before_it_goes_again() {
        use std::sync::atomic::Ordering::SeqCst;
        let (mut provider, listings, creates, server) = mkdir_fixture(
            |nth| match nth {
                0 => listing_json(&[], None),
                _ => listing_json(&[("N", "fresh", true)], None),
            },
            |_| 502,
        )
        .await;
        provider.mkdir("/fresh").await.unwrap();
        server.abort();
        assert_eq!((listings.load(SeqCst), creates.load(SeqCst)), (2, 1));

        let (mut provider, listings, creates, server) = mkdir_fixture(
            |_| listing_json(&[], None),
            |nth| if nth == 0 { 503 } else { 201 },
        )
        .await;
        provider.mkdir("/fresh").await.unwrap();
        server.abort();
        assert_eq!((listings.load(SeqCst), creates.load(SeqCst)), (2, 2));

        let (mut provider, _, creates, server) = mkdir_fixture(
            |nth| match nth {
                0 => listing_json(&[], None),
                _ => listing_json(&[("F", "fresh", false)], None),
            },
            |_| 500,
        )
        .await;
        let error = provider.mkdir("/fresh").await.unwrap_err();
        server.abort();
        assert!(
            matches!(error, ProviderError::AlreadyExists(_)),
            "{error:?}"
        );
        assert_eq!(creates.load(SeqCst), 1);

        let (mut provider, listings, creates, server) = mkdir_fixture(
            |nth| match nth {
                0..=3 => listing_json(&[], None),
                _ => listing_json(&[("N", "fresh", true)], None),
            },
            |_| 502,
        )
        .await;
        provider.mkdir("/fresh").await.unwrap();
        server.abort();
        assert_eq!((listings.load(SeqCst), creates.load(SeqCst)), (5, 4));

        // Made as `fresh <date and time>`: one more create would make another.
        let (mut provider, _, creates, server) = mkdir_fixture(
            |nth| match nth {
                0 => listing_json(&[("F", "Fresh", true), ("O", "fresh old", true)], None),
                _ => listing_json(
                    &[
                        ("F", "Fresh", true),
                        ("O", "fresh old", true),
                        ("N", "fresh 02-01-2027 05:43:05:238", true),
                    ],
                    None,
                ),
            },
            |_| 502,
        )
        .await;
        let error = provider.mkdir("/fresh").await.unwrap_err().to_string();
        server.abort();
        assert!(error.contains("'fresh 02-01-2027 05:43:05:238'"), "{error}");
        assert_eq!(creates.load(SeqCst), 1);

        let (mut provider, listings, creates, server) =
            mkdir_fixture(|_| listing_json(&[], None), |_| 503).await;
        let error = provider.mkdir("/fresh").await.unwrap_err();
        server.abort();
        assert!(error.to_string().contains("mkdir failed"), "{error}");
        assert_eq!((listings.load(SeqCst), creates.load(SeqCst)), (5, 4));
    }

    /// The answer to a delete can be lost after the folder was moved to the
    /// trash: the error says so, and the path is looked up again.
    #[tokio::test]
    async fn a_delete_that_is_not_confirmed_forgets_the_folder() {
        let app = axum::Router::new()
            .route(
                "/workdrive/api/v1/privatespace/ROOT/files",
                axum::routing::get(|| async { listing_json(&[("D", "docs", true)], None) }),
            )
            .route(
                "/workdrive/api/v1/files/D",
                axum::routing::patch(|| async { axum::http::StatusCode::BAD_GATEWAY }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.privatespace_id = Some("ROOT".into());
        provider.current_folder_id = "ROOT".into();
        provider.retry = HttpRetryConfig {
            base_delay_ms: 1,
            max_delay_ms: 5,
            ..HttpRetryConfig::default()
        };
        for (path, id) in [("/", "ROOT"), ("/docs", "D"), ("/docs/sub", "S")] {
            provider.folder_cache.insert(path.into(), id.into());
        }
        let error = provider.delete("/docs").await.unwrap_err().to_string();
        server.abort();
        assert!(error.contains("may be in the trash already"), "{error}");
        assert!(!provider.folder_cache.contains_key("/docs"));
        assert!(!provider.folder_cache.contains_key("/docs/sub"));
    }

    /// Beside `Docs`, Zoho makes `docs <date and time>` for a create of `docs`
    /// and answers a success. That folder goes to the trash by its id, only
    /// while it is empty, and the create fails; nothing else is touched. An
    /// answer without the name is settled by the parent's listing.
    #[tokio::test]
    async fn a_folder_made_under_another_name_is_removed_and_refused() {
        const OTHER: &str = "docs 02-01-2027 05:43:05:238";
        for (answered, listed, content, created, trashed) in [
            (Some("docs"), "docs", false, true, false),
            (Some(OTHER), OTHER, false, false, true),
            (Some(OTHER), OTHER, true, false, false),
            (None, OTHER, false, false, true),
            (None, "docs", false, true, false),
        ] {
            let case = format!("{answered:?} {listed} {content}");
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen = calls.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let seen = seen.clone();
                    async move {
                        let call = format!("{method} {}", uri.path());
                        let made = seen.lock().unwrap().iter().any(|c| c.starts_with("POST"));
                        seen.lock().unwrap().push(call.clone());
                        match call.trim_start_matches(|c| c != '/') {
                            "/workdrive/api/v1/privatespace/ROOT/files" if made => {
                                listing_json(&[("D", "Docs", true), ("N", listed, true)], None)
                            }
                            "/workdrive/api/v1/privatespace/ROOT/files" => {
                                listing_json(&[("D", "Docs", true)], None)
                            }
                            "/workdrive/api/v1/files/N/files" if content => {
                                listing_json(&[("F", "a.txt", false)], None)
                            }
                            "/workdrive/api/v1/files/N/files" => listing_json(&[], None),
                            _ => match answered {
                                Some(name) => serde_json::json!({
                                    "data": { "id": "N", "attributes": { "name": name } }
                                }),
                                None => serde_json::json!({ "data": { "id": "N" } }),
                            }
                            .to_string(),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut provider = ZohoWorkdriveProvider::new(config("com"));
            provider.endpoint_override = Some(format!("http://{addr}"));
            provider.test_access_token = Some("test-token".into());
            provider.connected = true;
            provider.privatespace_id = Some("ROOT".into());
            provider.folder_cache.insert("/".into(), "ROOT".into());
            provider.current_folder_id = "ROOT".into();

            let outcome = provider.mkdir("/docs").await;
            server.abort();
            let removals: Vec<String> = calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| !call.starts_with("GET") && !call.starts_with("POST"))
                .cloned()
                .collect();
            let expected: &[&str] = if trashed {
                &["PATCH /workdrive/api/v1/files/N"]
            } else {
                &[]
            };
            assert_eq!(removals, expected, "{case}");
            assert_eq!(outcome.is_ok(), created, "{case}: {outcome:?}");
            if let Err(error) = outcome {
                assert!(matches!(error, ProviderError::InvalidPath(_)), "{error:?}");
                let text = error.to_string();
                assert!(text.contains("'docs' and 'Docs'"), "{case}: {text}");
                assert!(text.contains(OTHER), "{case}: {text}");
                assert_eq!(
                    text.contains("moved to the trash"),
                    trashed,
                    "{case}: {text}"
                );
            }
        }
    }

    /// A provider over a WorkDrive stand-in where every folder is empty but
    /// `FULL` and the root, which lists `root(calls so far)`; `answer` is that to a
    /// create, and every call is recorded. With `loses_patches` a change
    /// arrives and its answer does not.
    async fn recorded_root(
        root: fn(&[String]) -> String,
        answer: serde_json::Value,
        loses_patches: bool,
    ) -> (
        ZohoWorkdriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let call = format!("{method} {}", uri.path());
                let so_far = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(call.clone());
                    seen.clone()
                };
                let text = match call.as_str() {
                    "GET /workdrive/api/v1/privatespace/ROOT/files" => root(&so_far),
                    "GET /workdrive/api/v1/files/FULL/files" => {
                        listing_json(&[("X", "x", false)], None)
                    }
                    _ if method == "GET" => listing_json(&[], None),
                    _ => answer.to_string(),
                };
                async move {
                    if loses_patches && method == "PATCH" {
                        // Closes the connection without an answer.
                        panic!("the answer is lost");
                    }
                    text
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.privatespace_id = Some("ROOT".into());
        provider.folder_cache.insert("/".into(), "ROOT".into());
        provider.current_folder_id = "ROOT".into();
        (provider, calls)
    }

    fn patches(calls: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        let calls = calls.lock().unwrap();
        let patches = calls.iter().filter(|call| call.starts_with("PATCH"));
        patches.cloned().collect()
    }

    /// The id in the answer to a create becomes a path of the cleanup: one
    /// that is no plain id names nothing, and one that was in the folder
    /// before is not what the create made. Here it is that of `Docs`, empty.
    #[tokio::test]
    async fn a_create_never_cleans_up_a_folder_it_did_not_make() {
        const OTHER: &str = "docs 02-01-2027 05:43:05:238";
        for (id, says) in [
            ("../files/D", "was not removed"),
            ("D?x=1", "was not removed"),
            ("D#x", "was not removed"),
            ("D", "was there already"),
        ] {
            let (mut provider, calls) = recorded_root(
                |_| listing_json(&[("D", "Docs", true)], None),
                serde_json::json!({ "data": { "id": id, "attributes": { "name": OTHER } } }),
                false,
            )
            .await;
            let error = provider.mkdir("/docs").await.unwrap_err().to_string();
            assert!(patches(&calls).is_empty(), "{id}: {calls:?}");
            assert!(error.contains(says), "{id}: {error}");
            let calls = calls.lock().unwrap();
            assert!(
                !calls
                    .iter()
                    .any(|call| call.contains("/files/")
                        && !call.ends_with("/privatespace/ROOT/files")),
                "{id}: {calls:?}"
            );
        }
    }

    /// The folder can be in the trash when the answer to that is lost.
    #[tokio::test]
    async fn a_cleanup_without_an_answer_is_not_told_as_undone() {
        const OTHER: &str = "docs 02-01-2027 05:43:05:238";
        let (mut provider, calls) = recorded_root(
            |calls| match calls.iter().any(|call| call.starts_with("POST")) {
                true => listing_json(&[("D", "Docs", true), ("N", OTHER, true)], None),
                false => listing_json(&[("D", "Docs", true)], None),
            },
            serde_json::json!({ "data": { "id": "N", "attributes": { "name": OTHER } } }),
            true,
        )
        .await;
        let error = provider.mkdir("/docs").await.unwrap_err().to_string();
        assert_eq!(patches(&calls), ["PATCH /workdrive/api/v1/files/N"]);
        assert!(error.contains("is not known"), "{error}");
        assert!(error.contains("'docs' and 'Docs'"), "{error}");
    }

    /// The folder found empty is the one removed, also when another has its
    /// name by then.
    #[tokio::test]
    async fn an_rmdir_removes_only_the_folder_it_found_empty() {
        let (mut provider, calls) = recorded_root(
            |calls| {
                let read = calls.iter().any(|call| call.ends_with("/files/A/files"));
                listing_json(&[(if read { "B" } else { "A" }, "a", true)], None)
            },
            serde_json::json!({}),
            false,
        )
        .await;
        provider.rmdir("/a").await.unwrap();
        assert_eq!(patches(&calls), ["PATCH /workdrive/api/v1/files/A"]);
        // Zoho takes the content along: the folder was read before.
        let calls = calls.lock().unwrap();
        let at = |call: &str| calls.iter().position(|seen| seen == call);
        let read = at("GET /workdrive/api/v1/files/A/files");
        assert!(
            read.is_some() && read < at("PATCH /workdrive/api/v1/files/A"),
            "{calls:?}"
        );
    }

    /// Neither a folder that holds something nor a file is removed.
    #[tokio::test]
    async fn an_rmdir_of_a_full_folder_or_a_file_changes_nothing() {
        let full: fn(&[String]) -> String = |_| listing_json(&[("FULL", "a", true)], None);
        let file: fn(&[String]) -> String = |_| listing_json(&[("F", "a", false)], None);
        for (what, root) in [("a full folder", full), ("a file", file)] {
            let (mut provider, calls) = recorded_root(root, serde_json::json!({}), false).await;
            assert!(provider.rmdir("/a").await.is_err(), "{what}");
            assert!(patches(&calls).is_empty(), "{what}: {calls:?}");
        }
    }

    /// After `/a` moved to `/b`, the cache still mapped `/a` (and `/a/sub`)
    /// to the moved folder: a new `/a` resolved to `/b`, and deleting `/a/x`
    /// deleted `/b/x`.
    #[tokio::test]
    async fn renaming_a_folder_forgets_its_cached_path_and_everything_under_it() {
        let mut p = provider_with_cached_folder_a().await;
        p.rename("/a", "/b").await.expect("rename");
        assert!(!p.folder_cache.contains_key("/a"));
        assert!(!p.folder_cache.contains_key("/a/sub"));
        assert!(
            p.folder_cache.contains_key("/ab"),
            "a sibling sharing the prefix stays"
        );
    }

    /// A WorkDrive double for a copy of `/a.txt` (id F) in the root: the copy
    /// answers `copy_answer`, and every PATCH (a rename) is recorded as
    /// "<id>:<name>".
    async fn copy_double(
        copy_answer: &'static str,
    ) -> (
        ZohoWorkdriveProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listing = r#"{"data":[{"id":"F","attributes":{"name":"a.txt","type":"file"}},{"id":"SUB","attributes":{"name":"sub","type":"folder"}}]}"#;
        let renames: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let seen = std::sync::Arc::clone(&renames);
        let app = axum::Router::new()
            .route(
                "/workdrive/api/v1/files/ROOT/files",
                axum::routing::get(move || async move { listing }),
            )
            .route(
                "/workdrive/api/v1/privatespace/ROOT/files",
                axum::routing::get(move || async move { listing }),
            )
            .route(
                "/workdrive/api/v1/files/F/copy",
                axum::routing::post(move || async move { copy_answer }),
            )
            .route(
                "/workdrive/api/v1/files/SUB/files",
                axum::routing::get(|| async { r#"{"data":[]}"# }),
            )
            .route(
                "/workdrive/api/v1/files/SUB",
                axum::routing::get(|| async {
                    r#"{"data":{"id":"SUB","attributes":{"name":"sub","type":"folder","parent_id":"ROOT","status":"1"}}}"#
                }),
            )
            .route(
                "/workdrive/api/v1/files/{id}",
                axum::routing::patch(
                    move |axum::extract::Path(id): axum::extract::Path<String>, body: String| {
                        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let name = value["data"]["attributes"]["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        seen.lock().unwrap().push(format!("{id}:{name}"));
                        // The item `DROPPED` is renamed, but the connection
                        // closes before any answer.
                        if id == "DROPPED" {
                            panic!("the server renamed DROPPED and dropped its answer");
                        }
                        // The item `REFUSED` cannot be renamed.
                        let status = if id == "REFUSED" {
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR
                        } else {
                            axum::http::StatusCode::OK
                        };
                        async move { (status, "{}") }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("ROOT".into());
        p.folder_cache.insert("/".to_string(), "ROOT".to_string());
        p.current_folder_id = "ROOT".to_string();
        (p, renames)
    }

    /// #1633 follow-up: the copy endpoint takes no name, so a copy under a
    /// new name (a paste into the same folder) renames the copy, by the id
    /// the server returned, and never the original.
    #[tokio::test]
    async fn a_copy_under_a_new_name_renames_the_copy_not_the_original() {
        for answer in [
            r#"{"data":[{"id":"C","attributes":{"name":"a.txt"},"type":"files"}]}"#,
            r#"{"data":{"id":"C","attributes":{"name":"a.txt"},"type":"files"}}"#,
            r#"{"data":[{"attributes":{"resource_id":"C","name":"a.txt"},"type":"files"}]}"#,
        ] {
            let (mut p, renames) = copy_double(answer).await;
            p.server_side_copy("/a.txt", "/a (copy).txt").await.unwrap();
            assert_eq!(
                *renames.lock().unwrap(),
                vec!["C:a (copy).txt".to_string()],
                "{answer}"
            );
        }
    }

    /// Quick F9: an answer naming the source as the copy renames nothing.
    #[tokio::test]
    async fn a_copy_whose_answer_names_the_source_renames_nothing() {
        let (mut p, renames) = copy_double(r#"{"data":[{"id":"F"}]}"#).await;
        let error = p
            .server_side_copy("/a.txt", "/a (copy).txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("named the original as the copy"), "{error}");
        assert!(renames.lock().unwrap().is_empty());
    }

    /// CodeRabbit on #1752: once the server made the copy, a failure of what
    /// follows is a partial copy that the copy pipeline never retries as a
    /// download and upload, even when its text holds a capability word
    /// ("not supported" in the destination name); a failed rename names the
    /// copy's id so it can be finished.
    #[tokio::test]
    async fn a_failure_after_the_server_copied_is_partial_and_never_falls_back() {
        for (answer, renamed) in [
            (r#"{"data":{}}"#, 0),
            // Greptile on #1752: an id that is no plain id would send the
            // rename to another item, here the original.
            (r#"{"data":[{"id":"../files/F"}]}"#, 0),
            (r#"{"data":[{"id":"F?x=1"}]}"#, 0),
            (r#"{"data":[{"id":"F"}]}"#, 0),
            (r#"{"data":[{"id":"REFUSED"}]}"#, 1usize),
            (r#"{"data":[{"id":"DROPPED"}]}"#, 1usize),
        ] {
            let (mut p, renames) = copy_double(answer).await;
            let outcome = crate::copy_fallback::server_side_copy_with_fallback(
                &mut p,
                "/a.txt",
                "/copy not supported.txt",
            )
            .await;
            let Err(ProviderError::PartialCopy(message)) = outcome else {
                panic!("{answer}: {outcome:?}");
            };
            assert!(message.contains("instead of copying again"), "{message}");
            let renames = renames.lock().unwrap().clone();
            if renamed == 0 {
                assert!(renames.is_empty(), "{answer}: {renames:?}");
            } else {
                // The failed rename may be retried, always on the copy.
                let id = if answer.contains("DROPPED") {
                    "DROPPED"
                } else {
                    "REFUSED"
                };
                assert!(!renames.is_empty(), "{answer}");
                assert!(
                    renames.iter().all(|r| r.starts_with(&format!("{id}:"))),
                    "{renames:?}"
                );
                // The server may have applied it: no name is asserted.
                assert!(message.contains(&format!("Look at item {id}")), "{message}");
                assert!(message.contains("is unknown"), "{message}");
                assert!(!message.contains("is there under the name"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn a_copy_that_keeps_its_name_sends_no_rename() {
        let (mut p, renames) = copy_double(r#"{"data":[{"id":"C"}]}"#).await;
        p.server_side_copy("/a.txt", "/sub/a.txt").await.unwrap();
        assert!(renames.lock().unwrap().is_empty());
    }

    /// CodeRabbit on #1752: a taken name is refused before the copy is made,
    /// under a new name and under the source's own.
    #[tokio::test]
    async fn a_copy_onto_a_taken_name_makes_no_copy() {
        use crate::providers::copy_stop::fixture;
        let listing = r#"{"data":[{"id":"F","attributes":{"name":"a.txt","type":"file"}},{"id":"G","attributes":{"name":"b.txt","type":"file"}}]}"#;
        let (base, seen) = fixture::serve(move |request, _| {
            let copied = r#"{"data":[{"id":"C","attributes":{"name":"a.txt"}}]}"#;
            let copy = request.starts_with("POST");
            fixture::reply(200, if copy { copied } else { listing })
        })
        .await;
        let (mut p, _) = copy_double("").await;
        p.endpoint_override = Some(base);
        for (to, taken) in [("/b.txt", true), ("/a.txt", true), ("/c.txt", false)] {
            let outcome = p.server_side_copy("/a.txt", to).await;
            assert_eq!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                taken,
                "{to}: {outcome:?}"
            );
            assert_eq!(seen.count("POST"), usize::from(!taken), "{to}");
        }
    }

    #[tokio::test]
    async fn a_copy_whose_answer_names_no_item_says_so_and_renames_nothing() {
        let (mut p, renames) = copy_double(r#"{"data":[]}"#).await;
        let error = p
            .server_side_copy("/a.txt", "/a (copy).txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("keeps the name a.txt instead of a (copy).txt"),
            "{error}"
        );
        assert!(renames.lock().unwrap().is_empty());
    }

    /// A move under a new name is two calls. When the move went through and
    /// the rename then failed before any answer (the connection dropped), the
    /// error returned past the cache cleanup, which ran only on an HTTP error
    /// status: `/a` still resolved to the folder now in `/d`.
    #[tokio::test]
    async fn a_move_whose_rename_fails_in_transport_still_forgets_the_cache() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listing = r#"{"data":[{"id":"A","attributes":{"name":"a","type":"folder"}}]}"#;
        // The error is the rename's: its PATCH is reached, not a lookup
        // before it that failed on a route the double lacks.
        let reached = std::sync::Arc::new(AtomicBool::new(false));
        let renamed = std::sync::Arc::clone(&reached);
        let unrouted: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let missed = std::sync::Arc::clone(&unrouted);
        let app = axum::Router::new()
            .fallback(move |method: axum::http::Method, uri: axum::http::Uri| {
                missed.lock().unwrap().push(format!("{method} {uri}"));
                async { axum::http::StatusCode::NOT_FOUND }
            })
            .route(
                "/workdrive/api/v1/files/ROOT/files",
                axum::routing::get(move || async move { listing }),
            )
            .route(
                "/workdrive/api/v1/privatespace/ROOT/files",
                axum::routing::get(move || async move { listing }),
            )
            .route(
                // `/d` is empty: the destination is free.
                "/workdrive/api/v1/files/D/files",
                axum::routing::get(|| async { r#"{"data":[]}"# }),
            )
            .route(
                "/workdrive/api/v1/files",
                axum::routing::patch(|| async { "{}" }),
            )
            .route(
                // The destination folder, read by its id.
                "/workdrive/api/v1/files/D",
                axum::routing::get(|| async {
                    r#"{"data":{"id":"D","attributes":{"name":"d","parent_id":"ROOT","status":1,"type":"folder"}}}"#
                }),
            )
            .route(
                // A handler that panics drops the connection without an
                // answer: a transport failure, as when the network goes.
                "/workdrive/api/v1/files/A",
                axum::routing::patch(move || {
                    renamed.store(true, Ordering::SeqCst);
                    async {
                        if std::hint::black_box(true) {
                            panic!("connection dropped");
                        }
                        ""
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        // A real private root: with none, a root name that is no team
        // folder is refused before any request.
        p.privatespace_id = Some("ROOT".into());
        for (path, id) in [("/", "ROOT"), ("/a", "A"), ("/a/sub", "SUB"), ("/d", "D")] {
            p.folder_cache.insert(path.to_string(), id.to_string());
        }
        p.current_folder_id = "ROOT".to_string();
        let outcome = p.rename("/a", "/d/b").await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(
            reached.load(Ordering::SeqCst),
            "the rename was never sent: {outcome:?}, unrouted {:?}",
            unrouted.lock().unwrap()
        );
        assert!(!p.folder_cache.contains_key("/a"), "{:?}", p.folder_cache);
        assert!(
            !p.folder_cache.contains_key("/a/sub"),
            "{:?}",
            p.folder_cache
        );
    }

    /// WorkDrive's rename and move name no conflict behaviour, so the
    /// destination is looked up first and a taken one refused before any
    /// call that changes something.
    #[tokio::test]
    async fn a_rename_onto_a_taken_name_is_refused_before_any_change() {
        use crate::providers::upload_progress::fixture::{serve_logged, Route};
        let listing = r#"{"data":[{"id":"A","attributes":{"name":"a","type":"folder"}},{"id":"B","attributes":{"name":"b.txt","type":"file"}}]}"#;
        let (base, _server, received) = serve_logged(vec![
            Route::get("/workdrive/api/v1/privatespace/ROOT/files", 200, listing),
            Route {
                method: axum::http::Method::PATCH,
                path: "/workdrive/api/v1/files/A",
                status: 200,
                body: "{}".to_string(),
                busy_first: false,
            },
        ])
        .await;
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(base);
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        // This fixture models a real private root, not a synthetic team root.
        p.privatespace_id = Some("ROOT".into());
        p.folder_cache.insert("/".to_string(), "ROOT".to_string());
        p.current_folder_id = "ROOT".to_string();
        let outcome = p.rename("/a", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(
            !received
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _)| *path == "/workdrive/api/v1/files/A"),
            "{:?}",
            received.lock().unwrap()
        );
    }

    /// The move keeps the old name: with `/dst/a.txt` there it put a second
    /// `a.txt` in `/dst` until the rename. The rename goes first, in the
    /// source folder.
    #[tokio::test]
    async fn a_move_whose_destination_holds_the_old_name_renames_first() {
        use crate::providers::upload_progress::fixture::{serve_logged, Route};
        let a = |id: &str| {
            format!(r#"{{"data":[{{"id":"{id}","attributes":{{"name":"a.txt","type":"file"}}}}]}}"#)
        };
        let patch = |path: &'static str| Route {
            method: axum::http::Method::PATCH,
            path,
            status: 200,
            body: "{}".to_string(),
            busy_first: false,
        };
        let (base, _server, received) = serve_logged(vec![
            Route::get(
                "/workdrive/api/v1/files/S",
                200,
                folder_detail("S", "src", "ROOT"),
            ),
            Route::get(
                "/workdrive/api/v1/files/D",
                200,
                folder_detail("D", "dst", "ROOT"),
            ),
            Route::get("/workdrive/api/v1/files/S/files", 200, a("FA")),
            Route::get("/workdrive/api/v1/files/D/files", 200, a("FA2")),
            patch("/workdrive/api/v1/files/FA"),
            patch("/workdrive/api/v1/files"),
        ])
        .await;
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(base);
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("ROOT".into());
        for (path, id) in [("/", "ROOT"), ("/src", "S"), ("/dst", "D")] {
            p.folder_cache.insert(path.to_string(), id.to_string());
        }
        p.current_folder_id = "ROOT".to_string();
        p.rename("/src/a.txt", "/dst/c.txt")
            .await
            .expect("rename then move");
        let changes: Vec<&str> = received
            .lock()
            .unwrap()
            .iter()
            .map(|(path, _)| *path)
            .filter(|path| !path.ends_with("/files") || *path == "/workdrive/api/v1/files")
            .filter(|path| {
                !["/workdrive/api/v1/files/S", "/workdrive/api/v1/files/D"].contains(path)
            })
            .collect();
        assert_eq!(
            changes,
            ["/workdrive/api/v1/files/FA", "/workdrive/api/v1/files"]
        );
    }

    /// A move to another folder under a new name is two calls. When the
    /// rename after the move was refused, the item stayed in the new folder
    /// under its old name while the error said nothing of it. The move is
    /// undone.
    #[tokio::test]
    async fn a_move_whose_rename_is_refused_is_moved_back() {
        use crate::providers::upload_progress::fixture::{serve_logged, Route};
        let patch = |path: &'static str, status: u16| Route {
            method: axum::http::Method::PATCH,
            path,
            status,
            body: "{}".to_string(),
            busy_first: false,
        };
        let (base, _server, received) = serve_logged(vec![
            Route::get(
                "/workdrive/api/v1/files/S",
                200,
                folder_detail("S", "src", "ROOT"),
            ),
            Route::get(
                "/workdrive/api/v1/files/D",
                200,
                folder_detail("D", "dst", "ROOT"),
            ),
            Route::get(
                "/workdrive/api/v1/files/S/files",
                200,
                r#"{"data":[{"id":"FA","attributes":{"name":"a.txt","type":"file"}}]}"#,
            ),
            Route::get("/workdrive/api/v1/files/D/files", 200, r#"{"data":[]}"#),
            patch("/workdrive/api/v1/files/FA", 403),
            patch("/workdrive/api/v1/files", 200),
        ])
        .await;
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(base);
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("ROOT".into());
        for (path, id) in [("/", "ROOT"), ("/src", "S"), ("/dst", "D")] {
            p.folder_cache.insert(path.to_string(), id.to_string());
        }
        p.current_folder_id = "ROOT".to_string();
        let outcome = p.rename("/src/a.txt", "/dst/c.txt").await;
        assert!(outcome.is_err(), "{outcome:?}");
        let changes: Vec<&str> = received
            .lock()
            .unwrap()
            .iter()
            .map(|(path, _)| *path)
            .filter(|path| !path.ends_with("/files") || *path == "/workdrive/api/v1/files")
            .filter(|path| {
                !["/workdrive/api/v1/files/S", "/workdrive/api/v1/files/D"].contains(path)
            })
            .collect();
        assert_eq!(
            changes,
            [
                "/workdrive/api/v1/files",
                "/workdrive/api/v1/files/FA",
                "/workdrive/api/v1/files"
            ]
        );
    }

    /// When the name the undo would take back was taken meanwhile (here
    /// the source folder lists another `a.txt` after the move), moving back
    /// would meet it: what WorkDrive does then is not documented. The move
    /// stays, and the error says where the item is.
    #[tokio::test]
    async fn an_undo_whose_way_back_is_taken_is_not_made() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let source_listings = Arc::new(AtomicUsize::new(0));
        let moves: Arc<Mutex<usize>> = Arc::default();
        let (listed, moved) = (Arc::clone(&source_listings), Arc::clone(&moves));
        let app = axum::Router::new()
            .route(
                "/workdrive/api/v1/files/S/files",
                axum::routing::get(move || {
                    // The source first, then another item under its name.
                    let id = if listed.fetch_add(1, Ordering::SeqCst) == 0 { "FA" } else { "FX" };
                    async move {
                        format!(
                            r#"{{"data":[{{"id":"{id}","attributes":{{"name":"a.txt","type":"file"}}}}]}}"#
                        )
                    }
                }),
            )
            .route(
                "/workdrive/api/v1/files/D/files",
                axum::routing::get(|| async { r#"{"data":[]}"# }),
            )
            .route(
                "/workdrive/api/v1/files",
                axum::routing::patch(move || {
                    *moved.lock().unwrap() += 1;
                    async { "{}" }
                }),
            )
            .route(
                "/workdrive/api/v1/files/S",
                axum::routing::get(|| async { folder_detail("S", "src", "ROOT") }),
            )
            .route(
                "/workdrive/api/v1/files/D",
                axum::routing::get(|| async { folder_detail("D", "dst", "ROOT") }),
            )
            .route(
                "/workdrive/api/v1/files/FA",
                axum::routing::patch(|| async { (axum::http::StatusCode::FORBIDDEN, "{}") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("ROOT".into());
        for (path, id) in [("/", "ROOT"), ("/src", "S"), ("/dst", "D")] {
            p.folder_cache.insert(path.to_string(), id.to_string());
        }
        p.current_folder_id = "ROOT".to_string();
        let outcome = p.rename("/src/a.txt", "/dst/c.txt").await;
        match outcome {
            Err(ProviderError::Other(message)) => {
                assert!(message.contains("now at /dst/a.txt"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(*moves.lock().unwrap(), 1, "no move back");
    }

    #[tokio::test]
    async fn deleting_a_folder_forgets_its_cached_path_and_everything_under_it() {
        let mut p = provider_with_cached_folder_a().await;
        p.rmdir("/a").await.expect("rmdir");
        assert!(!p.folder_cache.contains_key("/a"));
        assert!(!p.folder_cache.contains_key("/a/sub"));
    }

    /// #347: above the documented 250 MB of `POST /upload` (which answered a
    /// 287 MB file with 413), a file goes to the region's upload server.
    #[test]
    fn a_file_over_250_mb_takes_the_stream_upload() {
        let us = config("us");
        assert_eq!(large_upload_host(&us, 250 * 1000 * 1000), None);
        assert_eq!(
            large_upload_host(&us, 250 * 1000 * 1000 + 1),
            Some("upload.zoho.com")
        );
        assert_eq!(
            large_upload_host(&us, 287 * 1024 * 1024),
            Some("upload.zoho.com")
        );
        assert_eq!(large_upload_host(&us, 1024), None);
    }

    /// The versions listing logs its page number and byte count only: a
    /// page names the next one by a cursor URL, and its body the uploaders,
    /// which an INFO preview used to put in the log.
    #[test]
    fn the_versions_listing_logs_no_body_or_cursor() {
        let source = include_str!("zoho_workdrive.rs");
        let start = source
            .find("async fn list_versions(")
            .expect("list_versions");
        let end = start
            + source[start..]
                .find("async fn download_version(")
                .expect("next fn");
        let listing = &source[start..end];
        for shown in ["log_preview(", "{url}", "&url)", "{cursor}"] {
            let logged = ["info!(", "debug!(", "warn!("].iter().any(|macro_call| {
                listing
                    .split(macro_call)
                    .skip(1)
                    .any(|call| call.split(");").next().unwrap_or_default().contains(shown))
            });
            assert!(!logged, "the versions listing logs {shown}");
        }
    }

    #[test]
    fn a_log_preview_never_splits_a_character() {
        // "è" is two bytes; put its first byte at index 299 of a 300-byte cut.
        let text = format!("{}è rest", "a".repeat(299));
        assert_eq!(log_preview(&text, 300), "a".repeat(299));
        assert_eq!(log_preview("short", 300), "short");
    }

    /// A 200 that does not list the file is not an upload: the API leaves
    /// failed files out of its answer.
    #[test]
    fn a_stream_upload_counts_only_when_the_file_is_listed() {
        let stored =
            r#"{"data":[{"attributes":{"file_name":"big.bin","parent_id":"p1"},"type":"files"}]}"#;
        assert!(stream_upload_stored(stored, "big.bin"));
        assert!(!stream_upload_stored(stored, "other.bin"));
        assert!(!stream_upload_stored(r#"{"data":[]}"#, "big.bin"));
        assert!(!stream_upload_stored("<html>", "big.bin"));
    }

    /// The GUI reaches `upload()` through the DAG engine (`provider_upload_file`
    /// -> `run_dag_upload_leaf`, and `upload_files_batch`): the stream route is
    /// only taken if the graph for a large Zoho file is ONE whole-file node,
    /// whose executor calls `upload()`. A multipart fan-out would bypass it.
    #[test]
    fn the_gui_dag_sends_a_large_file_to_upload_whole() {
        use crate::providers::StorageProvider;
        let provider = ZohoWorkdriveProvider::new(config("eu"));
        let caps = provider.transfer_capabilities();
        let built = crate::transfer_dag::TransferDagBuilder::shaped_file(
            crate::transfer_dag::TransferDirection::Upload,
            &caps,
            300 * 1024 * 1024,
        );
        assert_eq!(built.transfer.len(), 1, "one whole-file node");
        assert_eq!(
            built.profile.upload_parts, 1,
            "one UploadFile, no UploadPart fan-out"
        );
    }

    /// The hosts the Upload Large File API page lists; the UK data centre has
    /// none there, so it keeps the single request rather than a guessed host.
    #[test]
    fn upload_server_per_region_is_the_documented_one() {
        for (region, host) in [
            ("us", Some("upload.zoho.com")),
            ("eu", Some("upload.zoho.eu")),
            ("in", Some("upload.zoho.in")),
            ("au", Some("upload.zoho.com.au")),
            ("jp", Some("upload.zoho.jp")),
            ("cn", Some("upload.zoho.com.cn")),
            ("ae", Some("files.zoho.ae")),
            ("ca", Some("upload.zohocloud.ca")),
            ("sa", Some("files.zoho.sa")),
            ("uk", None),
        ] {
            assert_eq!(config(region).upload_domain(), host, "{region}");
        }
        assert_eq!(large_upload_host(&config("uk"), 1 << 30), None);
    }

    #[test]
    fn api_domain_maps_each_region_to_correct_host() {
        assert_eq!(config("us").api_domain(), "www.zohoapis.com");
        assert_eq!(config("eu").api_domain(), "www.zohoapis.eu");
        assert_eq!(config("in").api_domain(), "www.zohoapis.in");
        assert_eq!(config("au").api_domain(), "www.zohoapis.com.au");
        assert_eq!(config("jp").api_domain(), "www.zohoapis.jp");
        assert_eq!(config("uk").api_domain(), "www.zohoapis.uk");
        assert_eq!(config("ca").api_domain(), "www.zohoapis.ca");
        assert_eq!(config("sa").api_domain(), "www.zohoapis.sa");
        // unknown region falls back to US
        assert_eq!(config("unknown").api_domain(), "www.zohoapis.com");
    }

    #[test]
    fn download_domain_differs_from_api_domain() {
        assert_eq!(config("us").download_domain(), "download.zoho.com");
        assert_eq!(config("eu").download_domain(), "download.zoho.eu");
        assert_eq!(config("ae").download_domain(), "files.zoho.ae");
        assert_eq!(config("sa").download_domain(), "files.zoho.sa");
        // API domain and download domain must not be equal
        assert_ne!(config("us").api_domain(), config("us").download_domain());
    }

    #[test]
    fn api_base_builds_workdrive_v1_url() {
        let c = config("eu");
        assert_eq!(c.api_base(), "https://www.zohoapis.eu/workdrive/api/v1");
        let c = config("us");
        assert_eq!(c.api_base(), "https://www.zohoapis.com/workdrive/api/v1");
    }

    #[test]
    fn move_request_body_targets_the_collection_endpoint_shape() {
        // Regression for #451: a per-file `/files/{id}/move` PATCH is refused by
        // the gateway (F6016). The relocation is a bulk write, so `data` must be
        // an array whose element carries the id — not a bare object.
        let body = move_request_body("file-123", "folder-456");
        let items = body["data"].as_array().expect("data must be an array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "file-123");
        assert_eq!(items[0]["type"], "files");
        assert_eq!(items[0]["attributes"]["parent_id"], "folder-456");
        // The id belongs to the element, never to the envelope.
        assert!(body.get("id").is_none());
    }

    #[test]
    fn zoho_native_export_info_maps_zoho_extensions() {
        let (product, format, office_ext) = zoho_native_export_info("zw").unwrap();
        assert_eq!(product, "writer");
        assert_eq!(format, "docx");
        assert_eq!(office_ext, ".docx");

        let (product, format, _) = zoho_native_export_info("ZohoSheet").unwrap();
        assert_eq!(product, "sheet");
        assert_eq!(format, "xlsx");

        let (product, _, _) = zoho_native_export_info("zp").unwrap();
        assert_eq!(product, "show");

        // non-zoho extensions return None
        assert!(zoho_native_export_info("pdf").is_none());
        assert!(zoho_native_export_info("jpg").is_none());
        assert!(zoho_native_export_info("").is_none());
    }

    #[test]
    fn parse_byte_amount_handles_units_separators_and_rejects_garbage() {
        // Binary units (1024 base), both spaced and glued, with thousands commas.
        assert_eq!(parse_byte_amount("0").unwrap(), 0);
        assert_eq!(parse_byte_amount("").unwrap(), 0);
        assert_eq!(parse_byte_amount("512").unwrap(), 512); // bare number = bytes
        assert_eq!(parse_byte_amount("1 KB").unwrap(), 1024);
        assert_eq!(parse_byte_amount("1kb").unwrap(), 1024);
        assert_eq!(parse_byte_amount("1 MiB").unwrap(), 1024 * 1024);
        assert_eq!(parse_byte_amount("5 GB").unwrap(), 5 * 1024 * 1024 * 1024);
        assert_eq!(parse_byte_amount("2,048 KB").unwrap(), 2048 * 1024);
        assert_eq!(parse_byte_amount("1.5 KB").unwrap(), 1536);
        // Unknown unit and negative/non-finite numbers are errors.
        assert!(parse_byte_amount("10 ZB").is_err());
        assert!(parse_byte_amount("-1 KB").is_err());
        assert!(parse_byte_amount("abc").is_err());
    }

    #[test]
    fn parse_byte_amount_value_reads_number_string_and_object_shapes() {
        use serde_json::json;
        assert_eq!(parse_byte_amount_value(&json!(4096)), Some(4096));
        assert_eq!(parse_byte_amount_value(&json!(1.0)), Some(1));
        assert_eq!(parse_byte_amount_value(&json!("2 KB")), Some(2048));
        assert_eq!(
            parse_byte_amount_value(&json!({"bytes": "1 MB"})),
            Some(1024 * 1024)
        );
        assert_eq!(parse_byte_amount_value(&json!({"value": 100})), Some(100));
        assert_eq!(parse_byte_amount_value(&json!(true)), None);
        assert_eq!(parse_byte_amount_value(&json!("garbage")), None);
    }

    #[test]
    fn parse_privatespace_id_accepts_array_and_object_shapes() {
        // Team accounts answer with a JSON:API list.
        let array = r#"{"data":[{"id":"fmip966f979e195e64ec78e6846976861eed5","attributes":{"name":"My Folders"}}]}"#;
        assert_eq!(
            parse_privatespace_id(array),
            Ok(Some("fmip966f979e195e64ec78e6846976861eed5".to_string()))
        );

        // Personal accounts may answer with a single object.
        let object = r#"{"data":{"id":"fmip9personal0000000000000000000000","attributes":{}}}"#;
        assert_eq!(
            parse_privatespace_id(object),
            Ok(Some("fmip9personal0000000000000000000000".to_string()))
        );

        // First element wins when several workspaces are returned.
        let many = r#"{"data":[{"id":"first"},{"id":"second"}]}"#;
        assert_eq!(parse_privatespace_id(many), Ok(Some("first".to_string())));
    }

    #[test]
    fn parse_privatespace_id_rejects_empty_and_malformed_bodies() {
        // Only a listing of none is no private space.
        assert_eq!(parse_privatespace_id(r#"{"data":[]}"#), Ok(None));
        for body in [
            r#"{"data":{}}"#,
            r#"{"errors":[{"title":"F6016"}]}"#,
            r#"{"data":[{"id":"fmip9"#,
            "",
            "not json",
        ] {
            assert_eq!(parse_privatespace_id(body), Err(()), "{body}");
        }
    }

    #[test]
    fn rclone_root_folder_id_from_discovery_rejects_team_id_fallback() {
        assert_eq!(
            rclone_root_folder_id_from_discovery(
                Some("fmip966f979e195e64ec78e6846976861eed5"),
                "team-id",
                Some("team-id"),
            )
            .as_deref(),
            Some("fmip966f979e195e64ec78e6846976861eed5")
        );
        assert_eq!(
            rclone_root_folder_id_from_discovery(None, "team-id", Some("team-id")),
            None,
            "team id is not a folder id"
        );
        assert_eq!(
            rclone_root_folder_id_from_discovery(None, "  ", Some("team-id")),
            None
        );
        assert_eq!(
            rclone_root_folder_id_from_discovery(None, "folder-not-team", Some("team-id"))
                .as_deref(),
            Some("folder-not-team")
        );
        assert_eq!(
            rclone_root_folder_id_from_discovery(Some(""), "", None),
            None
        );
    }

    #[test]
    fn no_team_error_does_not_demand_creating_a_team() {
        // #451: personal accounts cannot create a team, so the error must point
        // at region and WorkDrive availability, not at "create a team".
        let msg = NO_TEAM_NO_PRIVATESPACE_ERROR.to_lowercase();
        assert!(!msg.contains("create a team"));
        assert!(msg.contains("privatespace"));
        assert!(msg.contains("region"));
    }

    #[test]
    fn find_byte_amount_by_keys_walks_nested_objects_and_arrays() {
        use serde_json::json;
        let body = json!({
            "data": {
                "attributes": { "storage_quota": "5 GB", "storage_used": 1048576 }
            }
        });
        assert_eq!(
            find_byte_amount_by_keys(&body, ZOHO_TOTAL_QUOTA_KEYS),
            Some(5 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            find_byte_amount_by_keys(&body, ZOHO_USED_QUOTA_KEYS),
            Some(1048576)
        );
        // Array recursion + absent keys -> None.
        let arr = json!([{"noise": 1}, {"quota": "10 MB"}]);
        assert_eq!(
            find_byte_amount_by_keys(&arr, ZOHO_TOTAL_QUOTA_KEYS),
            Some(10 * 1024 * 1024)
        );
        assert_eq!(
            find_byte_amount_by_keys(&json!({"x": 1}), ZOHO_TOTAL_QUOTA_KEYS),
            None
        );
    }

    /// The quota read for a team (`T`) or a personal account against a double
    /// that answers the record with `status` and `attributes`, and the list of
    /// teams and the user's own list with `lists`. Without them the first is
    /// the record again and the second is refused.
    async fn quota_against(
        team: bool,
        status: u16,
        mut attributes: serde_json::Value,
        lists: Option<[(u16, &'static str); 2]>,
    ) -> Result<(u64, u64, u64), ProviderError> {
        // Zoho names every team, and a team without a name is not read.
        if team {
            attributes["name"] = "Team".into();
        }
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri| async move {
                let record = serde_json::json!({ "id": "T", "attributes": attributes });
                let path = uri.path().trim_start_matches("/workdrive/api/v1");
                let (status, body) = match (path, lists) {
                    ("/teams", Some([first, _])) => (first.0, first.1.to_string()),
                    ("/teams", None) => (status, serde_json::json!({"data": [record]}).to_string()),
                    ("/users/U/teams", lists) => {
                        let (status, body) = lists.map_or((403, "{}"), |[_, own]| own);
                        (status, body.to_string())
                    }
                    _ => (status, serde_json::json!({ "data": record }).to_string()),
                };
                (axum::http::StatusCode::from_u16(status).unwrap(), body)
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.team_id = team.then(|| "T".to_string());
        provider.account_id = Some("U".to_string());
        let info = provider.storage_info().await?;
        Ok((info.used, info.total, info.free))
    }

    /// An answer without a quota was given a total of 5 GB, for a team and
    /// for a personal account, and so was a personal account whose request
    /// had failed.
    #[tokio::test]
    async fn a_quota_zoho_leaves_out_is_not_invented() {
        for team in [true, false] {
            let read = |status, attributes| quota_against(team, status, attributes, None);
            let used_only = read(200, serde_json::json!({ "storage_used": 26 })).await;
            assert_eq!(used_only.unwrap(), (26, 0, 0), "team: {team}");
            let both = read(
                200,
                serde_json::json!({ "storage_used": 26, "storage_quota": 100 }),
            )
            .await;
            assert_eq!(both.unwrap(), (26, 100, 74), "team: {team}");
            let failed = read(503, serde_json::json!({})).await;
            assert!(failed.is_err(), "team: {team}: {failed:?}");
        }
    }

    const REFUSED: (u16, &str) = (403, "{}");
    const LISTED: (u16, &str) = (
        200,
        r#"{"data":[{"id":"T","attributes":{"name":"Team","storage_quota":100}}]}"#,
    );
    const OTHERS: (u16, &str) = (
        200,
        r#"{"data":[
            {"id":"A","attributes":{"name":"A","storage_used":7,"storage_quota":100}},
            {"id":"B","attributes":{"name":"B","storage_used":8,"storage_quota":200}}]}"#,
    );

    /// A team record without a limit sends the question to the lists of teams.
    /// When one fails the limit is not known, and "none" would replace the one
    /// saved on the profile.
    #[tokio::test]
    async fn a_list_of_teams_that_fails_is_not_a_team_without_a_limit() {
        let read = |lists| {
            let record = serde_json::json!({ "storage_used": 26 });
            quota_against(true, 200, record, Some(lists))
        };
        for lists in [
            [(503, "{}"), LISTED],
            [(200, "<html>"), LISTED],
            [REFUSED, (503, "{}")],
        ] {
            let failed = read(lists).await;
            assert!(failed.is_err(), "{lists:?}: {failed:?}");
        }
        assert_eq!(read([LISTED, REFUSED]).await.unwrap(), (26, 100, 74));
    }

    /// A user refused the list of all teams reads their own, as at connect.
    /// Refused both, the used bytes the team record gave are still shown.
    #[tokio::test]
    async fn a_user_refused_the_list_of_teams_keeps_the_used_bytes() {
        let read = |used: Option<u64>, lists| {
            let record = used.map_or(
                serde_json::json!({}),
                |used| serde_json::json!({ "storage_used": used }),
            );
            quota_against(true, 200, record, Some(lists))
        };
        for refusal in [REFUSED, (401, "{}"), (404, "{}")] {
            let own = read(Some(26), [refusal, LISTED]).await;
            assert_eq!(own.unwrap(), (26, 100, 74), "{refusal:?}");
            let both = read(Some(26), [refusal, refusal]).await;
            assert_eq!(both.unwrap(), (26, 0, 0), "{refusal:?}");
        }
        for used in [None, Some(0)] {
            let nothing = read(used, [REFUSED, REFUSED]).await;
            assert!(
                matches!(nothing, Err(ProviderError::PermissionDenied(_))),
                "{nothing:?}"
            );
            let limit = read(used, [REFUSED, LISTED]).await;
            assert_eq!(limit.unwrap(), (0, 100, 100), "the limit is known");
        }
    }

    /// The first figure of the answer was read when this team was not in the
    /// list, or when the answer was the record of a single team, so the card
    /// showed the space of another team.
    #[tokio::test]
    async fn the_figures_of_another_team_are_not_read() {
        let read = |lists| {
            let record = serde_json::json!({ "storage_used": 26 });
            quota_against(true, 200, record, Some(lists))
        };
        assert_eq!(read([OTHERS, OTHERS]).await.unwrap(), (26, 0, 0));
        assert_eq!(read([OTHERS, LISTED]).await.unwrap(), (26, 100, 74));
        const ALONE: (u16, &str) = (
            200,
            r#"{"data":{"id":"T","attributes":{"storage_quota":100}}}"#,
        );
        const OTHER: (u16, &str) = (
            200,
            r#"{"data":{"id":"A","attributes":{"storage_used":7,"storage_quota":100}}}"#,
        );
        const UNNAMED: (u16, &str) = (
            200,
            r#"{"data":{"attributes":{"storage_used":7,"storage_quota":100}}}"#,
        );
        assert_eq!(read([ALONE, REFUSED]).await.unwrap(), (26, 100, 74));
        assert_eq!(read([REFUSED, ALONE]).await.unwrap(), (26, 100, 74));
        for single in [OTHER, UNNAMED] {
            let own = read([REFUSED, single]).await;
            assert_eq!(own.unwrap(), (26, 0, 0), "{single:?}");
            let next = read([single, LISTED]).await;
            assert_eq!(next.unwrap(), (26, 100, 74), "{single:?}");
        }
    }

    /// A WorkDrive file can carry several external links, and the Manage
    /// list offers each one: revoking deletes the one picked, by its id.
    /// There was no `remove_share_link` at all, so the button only failed.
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
                async { (axum::http::StatusCode::NO_CONTENT, r#""#) }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(format!("http://{addr}"));
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;

        provider
            .remove_share_link_by_id("/a.txt", "abc123")
            .await
            .expect("deleted");
        let refused = provider.remove_share_link_by_id("/a.txt", "abc/../x").await;
        assert!(
            matches!(refused, Err(ProviderError::InvalidPath(_))),
            "{refused:?}"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            ["DELETE /workdrive/api/v1/links/abc123"]
        );
    }

    /// A version label is dotted whole numbers: anything else is no
    /// `revert_to` a version has.
    #[test]
    fn a_zoho_version_label_is_dotted_whole_numbers_only() {
        let label = |raw: &str| {
            super::version_label(
                &serde_json::value::RawValue::from_string(raw.to_string()).unwrap(),
            )
        };
        assert_eq!(label("2.0").as_deref(), Some("2.0"));
        assert_eq!(label("1.10").as_deref(), Some("1.10"));
        assert_eq!(label("3").as_deref(), Some("3.0"));
        assert_eq!(label(r#""4.0""#).as_deref(), Some("4.0"));
        assert_eq!(label(r#""1.10""#).as_deref(), Some("1.10"));
        for refused in [
            "1e3",
            "-1",
            "1.5e2",
            r#""2.""#,
            r#""1.-2""#,
            r#""unknown""#,
            r#""x""#,
            r#""""#,
        ] {
            assert_eq!(label(refused), None, "{refused}");
        }
    }

    /// WorkDrive answers a restore with the version it made: the restore is
    /// done when that version is on top, and not when another upload of the
    /// same size took its place meanwhile.
    #[tokio::test]
    async fn a_zoho_restore_is_confirmed_by_the_version_it_made() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        for (on_top, confirmed) in [("4.0", true), ("5.0", false)] {
            let restored = Arc::new(AtomicBool::new(false));
            let done = Arc::clone(&restored);
            let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
                let done = Arc::clone(&done);
                async move {
                    let version = |n: &str, at: u64, size: u64| {
                        format!(r#"{{"id":"r{n}","attributes":{{"version_number":{n},"created_time_in_milliseconds":{at},"file_size":{size}}}}}"#)
                    };
                    match uri.path() {
                        "/workdrive/api/v1/privatespace/PS/files" => {
                            r#"{"data":[{"id":"FILE9","attributes":{"name":"f.txt","type":"file"}}]}"#.to_string()
                        }
                        "/workdrive/api/v1/files/FILE9/versions" => {
                            let mut rows = vec![version("2.0", 1794841300000, 3), version("3.0", 1794841400000, 5)];
                            if done.load(Ordering::SeqCst) {
                                rows.push(version(on_top, 1794841500000, 3));
                            }
                            format!(r#"{{"data":[{}]}}"#, rows.join(","))
                        }
                        "/workdrive/api/v1/versions" => {
                            done.store(true, Ordering::SeqCst);
                            r#"{"data":{"id":"r40","type":"versions","attributes":{"version_number":4.0}}}"#.to_string()
                        }
                        _ => String::new(),
                    }
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.endpoint_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("test-token".into());
            p.connected = true;
            p.privatespace_id = Some("PS".into());
            p.current_folder_id = "PS".into();
            p.folder_cache.insert("/".into(), "PS".into());
            let outcome = p.restore_version("/f.txt", "FILE9:2.0").await;
            if confirmed {
                outcome.expect("the version the restore made is on top");
            } else {
                assert!(
                    matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("list its versions again")),
                    "{outcome:?}"
                );
            }
        }
    }

    /// A restore answered 504 by a gateway may have been applied behind it:
    /// applied and unconfirmed, never a failure to send again; WorkDrive's
    /// own 400 stays a plain refusal.
    #[tokio::test]
    async fn a_zoho_restore_a_gateway_answered_is_applied_and_not_confirmed() {
        for (status, applied) in [(504u16, true), (400, false)] {
            let app = axum::Router::new().fallback(axum::routing::any(
                move |uri: axum::http::Uri| async move {
                    use axum::response::IntoResponse;
                    let version = |n: &str, at: u64, size: u64| {
                        format!(r#"{{"id":"r{n}","attributes":{{"version_number":{n},"created_time_in_milliseconds":{at},"file_size":{size}}}}}"#)
                    };
                    match uri.path() {
                        "/workdrive/api/v1/privatespace/PS/files" => {
                            r#"{"data":[{"id":"FILE9","attributes":{"name":"f.txt","type":"file"}}]}"#
                                .into_response()
                        }
                        "/workdrive/api/v1/files/FILE9/versions" => format!(
                            r#"{{"data":[{},{}]}}"#,
                            version("2.0", 1794841300000, 3),
                            version("3.0", 1794841400000, 5)
                        )
                        .into_response(),
                        "/workdrive/api/v1/versions" => (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            r#"{"errors":[{"id":"F000","title":"refused"}]}"#,
                        )
                            .into_response(),
                        _ => String::new().into_response(),
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.endpoint_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("test-token".into());
            p.connected = true;
            p.privatespace_id = Some("PS".into());
            p.current_folder_id = "PS".into();
            p.folder_cache.insert("/".into(), "PS".into());
            let error = p
                .restore_version("/f.txt", "FILE9:2.0")
                .await
                .expect_err("not confirmed");
            server.abort();
            assert_eq!(
                super::super::was_applied(&error),
                applied,
                "{status}: {error:?}"
            );
            if applied {
                assert!(error.to_string().contains("gateway"), "{error}");
            }
        }
    }

    /// A restore whose answer breaks off names no version: it is reported
    /// applied but unconfirmed, even when a version of the restored size is
    /// then on top (another client's upload would pass for it).
    #[tokio::test]
    async fn an_interrupted_zoho_restore_answer_is_applied_but_unconfirmed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let restored = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&restored);
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            let done = Arc::clone(&done);
            async move {
                let version = |n: &str, at: u64, size: u64| {
                    format!(r#"{{"id":"r{n}","attributes":{{"version_number":{n},"created_time_in_milliseconds":{at},"file_size":{size}}}}}"#)
                };
                match uri.path() {
                    "/workdrive/api/v1/privatespace/PS/files" => {
                        r#"{"data":[{"id":"FILE9","attributes":{"name":"f.txt","type":"file"}}]}"#.to_string()
                    }
                    "/workdrive/api/v1/files/FILE9/versions" => {
                        let mut rows = vec![version("2.0", 1794841300000, 3), version("3.0", 1794841400000, 5)];
                        if done.load(Ordering::SeqCst) {
                            rows.push(version("5.0", 1794841500000, 3));
                        }
                        format!(r#"{{"data":[{}]}}"#, rows.join(","))
                    }
                    "/workdrive/api/v1/versions" => {
                        done.store(true, Ordering::SeqCst);
                        r#"{"data":{"id":"r40","type":"vers"#.to_string()
                    }
                    _ => String::new(),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        let outcome = p.restore_version("/f.txt", "FILE9:2.0").await;
        server.abort();
        let error = outcome.expect_err("an answer that names no version confirms nothing");
        assert!(super::super::was_applied(&error), "{error:?}");
        assert!(error.to_string().contains("named no version"), "{error}");
    }

    /// A restore is `POST /versions` with `revert_to` the version number and
    /// `resource_id` the resolved file id (the per-file promote route answers
    /// 404), and a version download asks the file's download with `?version=`
    /// the number, never the resource id.
    #[tokio::test]
    async fn a_version_is_restored_and_downloaded_by_its_number_on_the_documented_routes() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                let line = format!(
                    "{method} {}{} {body}",
                    uri.path(),
                    uri.query().map(|q| format!("?{q}")).unwrap_or_default()
                );
                seen.lock().unwrap().push(line.trim_end().to_string());
                async move {
                    match uri.path() {
                        "/workdrive/api/v1/privatespace/PS/files" => (
                            axum::http::StatusCode::OK,
                            r#"{"data":[{"id":"FILE9","attributes":{"name":"f.txt","type":"file"}}]}"#,
                        ),
                        // 3.0 is the file itself: the restore is of a past version.
                        "/workdrive/api/v1/files/FILE9/versions" => (
                            axum::http::StatusCode::OK,
                            r#"{"data":[
                                {"id":"r20","attributes":{"version_number":2.0,"created_time_in_milliseconds":1794841300000,"file_size":3}},
                                {"id":"r30","attributes":{"version_number":3.0,"created_time_in_milliseconds":1794841400000,"file_size":5}}
                            ]}"#,
                        ),
                        "/workdrive/api/v1/versions" => (axum::http::StatusCode::OK, "{}"),
                        // Version 3.0 answers a part: nothing is written.
                        "/dl/v1/workdrive/download/FILE9"
                            if uri.query().is_some_and(|q| q.contains("version=3.0")) =>
                        {
                            (axum::http::StatusCode::PARTIAL_CONTENT, "ol")
                        }
                        "/dl/v1/workdrive/download/FILE9" => (axum::http::StatusCode::OK, "old"),
                        _ => (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint"),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());

        let restored = p.restore_version("/f.txt", "FILE9:2.0").await;
        // The double lists the earlier current contents after the restore it
        // answered with success: the request went out, and the restore is not
        // reported done.
        assert!(
            matches!(&restored, Err(ProviderError::TransferFailed(m)) if m.contains("list its versions again")),
            "{restored:?}"
        );
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        p.download_version("/f.txt", "FILE9:2.0", out.to_str().unwrap())
            .await
            .expect("download");
        let partial = p
            .download_version("/f.txt", "FILE9:3.0", out.to_str().unwrap())
            .await;
        server.abort();
        assert!(partial.is_err(), "{partial:?}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "GET /dl/v1/workdrive/download/FILE9?version=3.0"),
            "the part was never asked for"
        );
        let calls = calls.lock().unwrap().clone();
        let restore: Vec<&String> = calls.iter().filter(|c| c.starts_with("POST ")).collect();
        assert_eq!(restore.len(), 1, "{calls:?}");
        assert!(
            restore[0].starts_with("POST /workdrive/api/v1/versions {"),
            "{calls:?}"
        );
        assert!(restore[0].contains(r#""revert_to":"2.0""#), "{calls:?}");
        assert!(restore[0].contains(r#""resource_id":"FILE9""#), "{calls:?}");
        assert!(
            calls
                .iter()
                .any(|c| c == "GET /dl/v1/workdrive/download/FILE9?version=2.0"),
            "{calls:?}"
        );
    }

    /// A cached path costs one read by id a folder on its way and no
    /// listing; once a folder above it has moved away (and another of its
    /// name took its place), the read catches it and the path is walked, so
    /// the listing goes to the folder there now.
    #[tokio::test]
    async fn a_cached_path_is_read_back_by_id_and_a_moved_ancestor_is_caught() {
        let (mut p, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "ROOT" => vec![("A2", "a", true)],
                "A2" => vec![("B2", "b", true)],
                _ => vec![],
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        cache_folder(&mut p, "/a", "A");
        cache_folder(&mut p, "/a/b", "B");
        p.list("/a/b").await.unwrap();
        // The leaf, then its ancestors again: a move after their first read
        // is seen before the folder is used.
        assert_eq!(read_by_id(), ["A", "B", "A"]);
        assert_eq!(listings_of(&requests, "B"), 1);
        assert_eq!(requests.lock().unwrap().len(), 1, "only b is listed");
        PLACED.with(|placed| {
            placed
                .borrow_mut()
                .insert("A".into(), ("a".into(), "ARCHIVE".into()))
        });
        p.list("/a/b").await.unwrap();
        server.abort();
        assert_eq!(read_by_id(), ["A", "B", "A", "A"]);
        assert_eq!(
            listings_of(&requests, "B"),
            1,
            "the moved b is not listed again"
        );
        assert_eq!(listings_of(&requests, "B2"), 1);
        assert_eq!(p.folder_cache.get("/a").map(String::as_str), Some("A2"));
    }

    /// `b` moved to the archive by another client while its parent `a` was
    /// read back: the chain is read from the top down, so `b` is read after
    /// the move, the cache is not trusted, and the path is walked to the `b`
    /// there now, never listing the moved one.
    #[tokio::test]
    async fn a_folder_moved_between_the_reads_of_its_chain_is_not_acted_in() {
        let (mut p, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "ROOT" => vec![("A", "a", true)],
                "A" => vec![("B2", "b", true)],
                _ => vec![],
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        cache_folder(&mut p, "/a", "A");
        cache_folder(&mut p, "/a/b", "B");
        MOVE_ON_READ
            .with(|hook| *hook.borrow_mut() = Some(("A".into(), "B".into(), "ARCHIVE".into())));
        p.list("/a/b").await.unwrap();
        server.abort();
        assert_eq!(&read_by_id()[..2], ["A", "B"]);
        assert_eq!(listings_of(&requests, "B"), 0, "the moved b was listed");
        assert_eq!(listings_of(&requests, "B2"), 1);
        assert_eq!(p.folder_cache.get("/a/b").map(String::as_str), Some("B2"));
    }

    /// A delete with `b` moved to the archive while `a` was read back: the
    /// trash goes to the file in the `b` at the path now, never to the one
    /// in the moved `b`.
    #[tokio::test]
    async fn a_delete_with_a_folder_moved_between_the_reads_trashes_the_file_there_now() {
        let (mut p, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "ROOT" => vec![("A", "a", true)],
                "A" => vec![("B2", "b", true)],
                "B" => vec![("F1", "f.txt", false)],
                "B2" => vec![("F2", "f.txt", false)],
                _ => vec![],
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        cache_folder(&mut p, "/a", "A");
        cache_folder(&mut p, "/a/b", "B");
        MOVE_ON_READ
            .with(|hook| *hook.borrow_mut() = Some(("A".into(), "B".into(), "ARCHIVE".into())));
        p.delete("/a/b/f.txt")
            .await
            .expect("the file at the path is trashed");
        server.abort();
        let patched: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, _)| id.strip_prefix("PATCH ").map(str::to_string))
            .collect();
        assert_eq!(patched, ["F2"]);
        assert_eq!(listings_of(&requests, "B"), 0, "the moved b was listed");
    }

    /// The team folder `Team` renamed by another client while its child `b`
    /// is read back: the team folder is read again after the leaf, and the
    /// file under the renamed folder is not trashed, where before the team
    /// folder was confirmed only before its children.
    #[tokio::test]
    async fn a_delete_under_a_team_folder_renamed_during_the_reads_is_not_acted_in() {
        let (mut p, requests, server) = listing_fixture(|id, query, _| {
            let body = match id {
                "TEAM" if query.contains("page%5Boffset%5D=0") => {
                    let name = PLACED
                        .with(|placed| placed.borrow().get("T1").map(|(name, _)| name.clone()));
                    serde_json::json!({ "data": [{ "id": "T1",
                        "attributes": { "name": name.unwrap_or_else(|| "Team".into()) } }] })
                    .to_string()
                }
                "TEAM" => r#"{"data":[]}"#.to_string(),
                "T1" => listing_json(&[("B", "b", true)], Some((false, None))),
                "B" => listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                _ => listing_json(&[], Some((false, None))),
            };
            (200, vec![], body)
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        cache_folder(&mut p, "/Team", "T1");
        cache_folder(&mut p, "/Team/b", "B");
        RENAME_ON_READ
            .with(|hook| *hook.borrow_mut() = Some(("B".into(), "T1".into(), "Team-old".into())));
        let deleted = p.delete("/Team/b/f.txt").await;
        server.abort();
        assert!(deleted.is_err(), "{deleted:?}");
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
            "{requests:?}"
        );
    }

    /// `a` itself moved to the archive by another client while its child
    /// `b` was read back: `b` still names `a` as its parent, so only the
    /// read of `a` after `b` shows the move, and the path is walked to the
    /// folders there now, never listing the moved `b`.
    #[tokio::test]
    async fn an_ancestor_moved_after_its_read_is_not_acted_in() {
        let (mut p, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "ROOT" => vec![("A2", "a", true)],
                "A2" => vec![("B2", "b", true)],
                _ => vec![],
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        cache_folder(&mut p, "/a", "A");
        cache_folder(&mut p, "/a/b", "B");
        MOVE_ON_READ
            .with(|hook| *hook.borrow_mut() = Some(("B".into(), "A".into(), "ARCHIVE".into())));
        p.list("/a/b").await.unwrap();
        server.abort();
        assert_eq!(&read_by_id()[..3], ["A", "B", "A"]);
        assert_eq!(listings_of(&requests, "B"), 0, "the moved b was listed");
        assert_eq!(listings_of(&requests, "B2"), 1);
        assert_eq!(p.folder_cache.get("/a/b").map(String::as_str), Some("B2"));
    }

    /// A delete with `a` itself moved to the archive while its child `b` was
    /// read back: the file in the moved `b` is never trashed; the path is
    /// walked to the folders there now and their file is the one trashed.
    #[tokio::test]
    async fn a_delete_with_an_ancestor_moved_after_its_read_trashes_the_file_there_now() {
        let (mut p, requests, server) = listing_fixture(|id, _, _| {
            let entries = match id {
                "ROOT" => vec![("A2", "a", true)],
                "A2" => vec![("B2", "b", true)],
                "B" => vec![("F1", "f.txt", false)],
                "B2" => vec![("F2", "f.txt", false)],
                _ => vec![],
            };
            (200, vec![], listing_json(&entries, Some((false, None))))
        })
        .await;
        cache_folder(&mut p, "/a", "A");
        cache_folder(&mut p, "/a/b", "B");
        MOVE_ON_READ
            .with(|hook| *hook.borrow_mut() = Some(("B".into(), "A".into(), "ARCHIVE".into())));
        p.delete("/a/b/f.txt")
            .await
            .expect("the file at the path is trashed");
        server.abort();
        let patched: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, _)| id.strip_prefix("PATCH ").map(str::to_string))
            .collect();
        assert_eq!(patched, ["F2"]);
        assert_eq!(listings_of(&requests, "B"), 0, "the moved b was listed");
    }

    /// The team folder discovery found as `Docs` (T1) was renamed by another
    /// client and a new `Docs` (T2) made: T1 read back by id no longer says
    /// `Docs`, the team folders are discovered again, and the path resolves
    /// to T2. An unchanged team folder costs its one read. A workspaces
    /// mapping is replaced by a team folders listing read whole, and kept
    /// when that listing breaks off; when discovery gives no mapping to
    /// confirm, the operation is refused.
    #[tokio::test]
    async fn a_renamed_team_folder_is_never_acted_in() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Phase 0: the two folders, whole. Phase 1: a full page, then a
        // second page that fails. Phase 2: no team folders.
        let phase = std::sync::Arc::new(AtomicUsize::new(0));
        let phasing = std::sync::Arc::clone(&phase);
        let (mut p, _requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            let body = match (id, phasing.load(Ordering::SeqCst)) {
                ("TEAM", 0) => r#"{"data":[{"id":"T1","attributes":{"name":"Archive"}},{"id":"T2","attributes":{"name":"Docs"}}]}"#.to_string(),
                ("TEAM", 1) if query.contains(&second) => return (503, vec![], String::new()),
                ("TEAM", 1) => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                    .map(|i| {
                        serde_json::json!({ "id": format!("F{i}"),
                        "attributes": { "name": format!("Team {i}") } })
                    })
                    .collect();
                serde_json::json!({ "data": page }).to_string()
                }
                ("TEAM", _) => r#"{"data":[]}"#.to_string(),
                _ => listing_json(&[], Some((false, None))),
            };
            (200, vec![], body)
        })
        .await;
        p.team_id = Some("TEAM".into());
        let place = |id: &str, name: &str| {
            PLACED.with(|placed| {
                placed
                    .borrow_mut()
                    .insert(id.into(), (name.into(), "TEAM".into()))
            })
        };
        p.team_folders = vec![("T2".into(), "Docs".into())];
        p.team_folders_source = Some(TeamFolderSource::TeamFolders);
        place("T2", "Docs");
        assert_eq!(p.resolve_path("/Docs").await.unwrap(), "T2");
        assert_eq!(read_by_id(), ["T2"]);

        // A workspaces mapping is replaced by the team folders listing read
        // whole: /Docs is the team folder T2 it names.
        p.team_folders = vec![("T1".into(), "Docs".into())];
        p.team_folders_source = Some(TeamFolderSource::Workspaces);
        place("T1", "Archive");
        assert_eq!(p.resolve_path("/Docs").await.unwrap(), "T2");
        assert_eq!(
            p.team_folders,
            vec![
                ("T1".into(), "Archive".into()),
                ("T2".into(), "Docs".into())
            ]
        );
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::TeamFolders));

        // A team folders listing that breaks off is no answer: refused, and
        // the workspaces mapping kept as it was.
        phase.store(1, Ordering::SeqCst);
        p.team_folders = vec![("T1".into(), "Docs".into())];
        p.team_folders_source = Some(TeamFolderSource::Workspaces);
        let cut_short = p.resolve_path("/Docs").await;
        assert!(
            matches!(&cut_short, Err(ProviderError::ServerError(m)) if m.contains("could not be confirmed")),
            "{cut_short:?}"
        );
        assert_eq!(p.team_folders, vec![("T1".into(), "Docs".into())]);
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::Workspaces));

        phase.store(2, Ordering::SeqCst);
        p.team_folders_source = Some(TeamFolderSource::TeamFolders);
        let unconfirmed = p.resolve_path("/Docs").await;
        server.abort();
        assert!(
            matches!(&unconfirmed, Err(ProviderError::ServerError(m)) if m.contains("could not be confirmed")),
            "{unconfirmed:?}"
        );
    }

    /// A team folder `Docs` (T1) kept from connect and gone since, while the
    /// team folders listing is refused (403) and the workspaces answer whole
    /// without `Docs`: the replacement refused when `/Docs` is confirmed is
    /// refused the same way by the root refresh that follows, so the
    /// private `Docs/f.txt` is never trashed in place of the team folder's.
    #[tokio::test]
    async fn a_root_refresh_does_not_let_workspaces_replace_kept_team_folders() {
        let (mut p, requests, server) = listing_fixture(|id, query, _| match id {
            "TEAM" if query.contains("page%5Boffset") => (403, vec![], String::new()),
            "TEAM" => (
                200,
                vec![],
                r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
            ),
            "ROOT" => (
                200,
                vec![],
                listing_json(&[("P1", "Docs", true)], Some((false, None))),
            ),
            "P1" => (
                200,
                vec![],
                listing_json(&[("F1", "f.txt", false)], Some((false, None))),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.keep_team_folders(
            TeamFolderSource::TeamFolders,
            vec![("T1".into(), "Docs".into())],
        );
        let first = p.delete("/Docs/f.txt").await;
        assert!(first.is_err(), "{first:?}");
        let root = p.list("/").await;
        let second = p.delete("/Docs/f.txt").await;
        server.abort();
        assert!(root.is_err(), "{root:?}");
        assert!(second.is_err(), "{second:?}");
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::TeamFolders));
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
            "the private Docs/f.txt was trashed: {requests:?}"
        );
    }

    /// A connect of a connected provider that fails half way (the private
    /// space lookup is rate limited) keeps nothing of the connection before:
    /// not connected, and no root, team or private space of the earlier one
    /// left for an operation to act in.
    #[tokio::test]
    async fn a_failed_connect_keeps_nothing_of_the_earlier_connection() {
        for teams_answer in [true, false] {
            let (mut p, _requests, server) = listing_fixture(move |id, _query, _| match id {
                "" if teams_answer => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"TEAM2","attributes":{"name":"Two"}}]}"#.to_string(),
                ),
                "" => (503, vec![], String::new()),
                _ => (429, vec![], String::new()),
            })
            .await;
            p.team_id = Some("OLD".into());
            p.privatespace_id = Some("ROOT".into());
            p.account_email = Some("old@example.com".into());
            p.team_user_id = Some("OLDUSER".into());
            p.trashed_team_folders = vec![("RETIRED".into(), "Gone".into())];
            p.keep_team_folders(
                TeamFolderSource::TeamFolders,
                vec![("T1".into(), "Docs".into())],
            );
            let connected = p.connect().await;
            server.abort();
            assert!(connected.is_err(), "{teams_answer}: {connected:?}");
            if teams_answer {
                assert!(
                    matches!(&connected, Err(ProviderError::ServerError(m)) if m.contains("try again")),
                    "{connected:?}"
                );
            }
            assert!(!p.is_connected());
            assert!(p.folder_cache.is_empty(), "{:?}", p.folder_cache);
            assert!(p.current_folder_id.is_empty());
            assert!(p.privatespace_id.is_none());
            assert!(p.team_folders.is_empty());
            assert!(p.trashed_team_folders.is_empty(), "{teams_answer}");
            assert!(p.account_email.is_none(), "{teams_answer}");
            assert!(p.team_user_id.is_none(), "{teams_answer}");
            // No root to act in: the operations refuse before any request.
            let root = p.list("/").await;
            assert!(matches!(root, Err(ProviderError::NotConnected)), "{root:?}");
            let docs = p.resolve_path("/Docs").await;
            assert!(matches!(docs, Err(ProviderError::NotConnected)), "{docs:?}");
        }
    }

    #[test]
    fn zoho_identity_uses_account_and_team_ids_and_resume_prefers_team_user() {
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        assert!(p.sync_namespace_identity().is_none());
        p.connected = true;
        p.account_id = Some("user-a".into());
        p.team_id = Some("team-a".into());
        p.account_email = Some("shared@example.test".into());
        let stable = serde_json::json!(["zohoworkdrive", "user-a", "team-a"]).to_string();
        assert_eq!(
            p.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert_eq!(p.resume_account().as_deref(), Some(stable.as_str()));
        assert!(!stable.contains("shared@example.test"));

        p.team_user_id = Some("team-user".into());
        assert_eq!(
            p.resume_account_for_team_user().as_deref(),
            Some("team-user")
        );
        p.team_user_id = None;
        p.account_email = Some("renamed@example.test".into());
        assert_eq!(
            p.resume_account_for_team_user().as_deref(),
            Some(stable.as_str())
        );

        p.account_id = Some("user-b".into());
        assert_ne!(
            p.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        p.account_id = Some("user-a".into());
        p.team_id = Some("team-b".into());
        assert_ne!(
            p.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        p.team_id = None;
        let personal = serde_json::json!(["zohoworkdrive", "personal", "user-a"]).to_string();
        assert_eq!(
            p.sync_namespace_identity().as_deref(),
            Some(personal.as_str())
        );
        assert_eq!(p.resume_account().as_deref(), Some(personal.as_str()));
        p.account_id = Some("user-b".into());
        assert_ne!(
            p.sync_namespace_identity().as_deref(),
            Some(personal.as_str())
        );

        p.account_id = None;
        assert!(p.sync_namespace_identity().is_none());
        assert_eq!(p.resume_account().as_deref(), Some("renamed@example.test"));
        p.forget_connection();
        assert!(p.account_id.is_none());
        assert!(p.team_id.is_none());
        assert!(p.account_email.is_none());
        assert!(p.sync_namespace_identity().is_none());
    }

    #[tokio::test]
    async fn zoho_personal_identity_uses_account_id_without_team() {
        let mut identities = Vec::new();
        for account_id in ["user-a", "user-b"] {
            let account = account_id.to_string();
            let (mut p, _requests, server) = listing_fixture(move |id, _query, nth| {
                if id == "me" {
                    return (
                        200,
                        vec![],
                        serde_json::json!({
                            "data": {
                                "id": account.clone(),
                                "attributes": {"email_id": "shared@example.test"}
                            }
                        })
                        .to_string(),
                    );
                }
                if id.is_empty() || (id == account.as_str() && nth == 0) {
                    return (200, vec![], r#"{"data":[]}"#.to_string());
                }
                if id == account.as_str() && nth == 1 {
                    return (
                        200,
                        vec![],
                        r#"{"data":{"id":"PERSONAL_ROOT","attributes":{}}}"#.to_string(),
                    );
                }
                (500, vec![], format!("unexpected {id} request {nth}"))
            })
            .await;
            p.connect().await.unwrap();
            server.abort();

            let stable = serde_json::json!(["zohoworkdrive", "personal", account_id]).to_string();
            assert_eq!(
                p.sync_namespace_identity().as_deref(),
                Some(stable.as_str())
            );
            assert_eq!(p.endpoint_identity().account, stable);
            assert!(p.team_id.is_none());
            p.account_email = Some("renamed@example.test".into());
            assert_eq!(
                p.sync_namespace_identity().as_deref(),
                Some(stable.as_str())
            );
            identities.push(stable);
        }
        assert_ne!(identities[0], identities[1]);
    }

    #[tokio::test]
    async fn zoho_unauthenticated_reconnect_clears_identity() {
        let mut p = ZohoWorkdriveProvider::new(config("com"))
            .with_profile_id("missing-zoho-stable-identity");
        p.connected = true;
        p.account_id = Some("user-a".into());
        p.team_id = Some("team-a".into());
        p.account_email = Some("shared@example.test".into());
        p.team_user_id = Some("team-user".into());
        assert!(!p.is_authenticated());

        assert!(p.connect().await.is_err());
        assert!(!p.is_connected());
        assert!(p.account_id.is_none());
        assert!(p.team_id.is_none());
        assert!(p.team_user_id.is_none());
        assert!(p.account_email.is_none());
        assert!(p.sync_namespace_identity().is_none());
        assert!(p.resume_account().is_none());
    }

    /// A team folder trashed since connect is scanned by the trash listing
    /// after a reconnect that finds the same account (by its id, the email
    /// being optional) and team, and not after one that finds another team
    /// or another account of the same team.
    #[tokio::test]
    async fn a_reconnect_to_the_same_team_keeps_the_trashed_team_folders() {
        // A connect cancelled after it found its account and team (not
        // connected) leaves the connection retired before it as it was;
        // an established one is retired in its place.
        for connected in [false, true] {
            let mut p = ZohoWorkdriveProvider::new(config("com"));
            p.retired_connection = Some(RetiredConnection {
                account_id: "U1".into(),
                team_id: "TEAM".into(),
                trashed_team_folders: vec![("ORIGINAL".into(), "Gone".into())],
                had_team_folders: true,
            });
            p.connected = connected;
            p.account_id = Some("U1".into());
            p.team_id = Some("TEAM".into());
            p.retire_connection();
            let retired = p.retired_connection.as_ref().expect("a retired connection");
            assert_eq!(
                retired.trashed_team_folders.is_empty(),
                connected,
                "connected {connected}: {retired:?}"
            );
            assert!(!p.connected);
        }

        for (team, account, email, kept) in [
            ("TEAM", "U1", false, true),
            ("TEAM2", "U1", true, false),
            ("TEAM", "U2", true, false),
        ] {
            let (mut p, requests, server) = listing_fixture(move |id, query, _| match id {
                "me" => {
                    let attributes = if email {
                        serde_json::json!({ "email_id": "u@example.com" })
                    } else {
                        serde_json::json!({})
                    };
                    (
                        200,
                        vec![],
                        serde_json::json!({ "data": { "id": account, "attributes": attributes } })
                            .to_string(),
                    )
                }
                "" => (
                    200,
                    vec![],
                    serde_json::json!({ "data": [{ "id": team, "attributes": { "name": "Team" } }] })
                        .to_string(),
                ),
                "TEAM" | "TEAM2" if query.contains("page%5Boffset") => {
                    (200, vec![], r#"{"data":[]}"#.to_string())
                }
                "TEAM" | "TEAM2" | "U1" | "U2" => (404, vec![], String::new()),
                _ => (200, vec![], r#"{"data":[]}"#.to_string()),
            })
            .await;
            p.account_id = Some("U1".into());
            p.account_email = Some("u@example.com".into());
            p.team_id = Some("TEAM".into());
            p.trashed_team_folders = vec![("RETIRED".into(), "Gone".into())];
            p.connected = true;
            p.connect().await.expect("reconnect");
            let asked_before = requests.lock().unwrap().len();
            let _ = p.list_trash().await;
            server.abort();
            let scanned = requests.lock().unwrap()[asked_before..]
                .iter()
                .any(|(id, _)| id == "RETIRED");
            assert_eq!(scanned, kept, "{team} {account}");
            assert_eq!(p.trashed_team_folders.is_empty(), !kept, "{team} {account}");
        }
    }

    /// A reconnect of the same account to the same team whose two listings
    /// are both refused (403): the team folders known before are not read
    /// as an empty team, so `/Docs`, a team folder before, stays unresolved
    /// and the private `Docs/f.txt` is not trashed; for another account the
    /// refusals settle as before.
    #[tokio::test]
    async fn a_reconnect_refused_by_both_listings_keeps_known_team_folders_unread() {
        for (account, unread) in [("U1", true), ("U2", false)] {
            let (mut p, requests, server) = listing_fixture(move |id, _query, _| match id {
                "me" => (
                    200,
                    vec![],
                    serde_json::json!({ "data": { "id": account, "attributes": {} } }).to_string(),
                ),
                "" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"TEAM","attributes":{"name":"Team"}}]}"#.to_string(),
                ),
                "TEAM" => (403, vec![], String::new()),
                "U1" | "U2" => (200, vec![], r#"{"data":[{"id":"ROOT"}]}"#.to_string()),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            })
            .await;
            p.connected = true;
            p.account_id = Some("U1".into());
            p.team_id = Some("TEAM".into());
            p.keep_team_folders(
                TeamFolderSource::TeamFolders,
                vec![("T1".into(), "Docs".into())],
            );
            p.connect().await.expect("reconnect");
            assert_eq!(p.team_folders_unknown(), unread, "{account}");
            if unread {
                let deleted = p.delete("/Docs/f.txt").await;
                assert!(deleted.is_err(), "{deleted:?}");
                assert!(
                    !requests
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(id, _)| id.starts_with("PATCH")),
                    "the private Docs/f.txt was trashed"
                );
            }
            server.abort();
        }
    }

    /// A reconnect of the same account to the same team whose team folders
    /// listing is not offered (403) and whose workspaces are none: the team
    /// folders known before are not read as an empty team, at the connect
    /// nor at the read again a delete makes, so the private `Docs/f.txt` is
    /// not trashed; for another account the empty answer settles.
    #[tokio::test]
    async fn a_reconnect_with_no_workspaces_keeps_known_team_folders_unread() {
        for (account, unread) in [("U1", true), ("U2", false)] {
            let (mut p, requests, server) = listing_fixture(move |id, query, _| match id {
                "me" => (
                    200,
                    vec![],
                    serde_json::json!({ "data": { "id": account, "attributes": {} } }).to_string(),
                ),
                "" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"TEAM","attributes":{"name":"Team"}}]}"#.to_string(),
                ),
                "TEAM" if query.contains("page%5Boffset") => (403, vec![], String::new()),
                "TEAM" => (
                    200,
                    vec![],
                    r#"{"data":[],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "U1" | "U2" => (200, vec![], r#"{"data":[{"id":"ROOT"}]}"#.to_string()),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            })
            .await;
            p.connected = true;
            p.account_id = Some("U1".into());
            p.team_id = Some("TEAM".into());
            p.keep_team_folders(
                TeamFolderSource::TeamFolders,
                vec![("T1".into(), "Docs".into())],
            );
            p.connect().await.expect("reconnect");
            assert_eq!(p.team_folders_unknown(), unread, "{account}");
            if unread {
                let deleted = p.delete("/Docs/f.txt").await;
                assert!(deleted.is_err(), "{deleted:?}");
                assert!(p.team_folders_unknown(), "the read again settled it");
                assert!(
                    !requests
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(id, _)| id.starts_with("PATCH")),
                    "the private Docs/f.txt was trashed"
                );
            }
            server.abort();
        }
    }

    /// A connection that knew the team folder `Docs` ends in a failed
    /// reconnect (the private space lookup is rate limited) or in a
    /// disconnect; the next connect finds the same account and team, and
    /// both listings refuse (403). The team folders known before are not
    /// read as an empty team: `/Docs` stays unresolved and the private
    /// `Docs/f.txt` is not trashed. The failed connect leaves the provider
    /// not connected all the same.
    #[tokio::test]
    async fn a_failed_reconnect_or_a_disconnect_keeps_known_team_folders_unread() {
        for ends_by_failing in [true, false] {
            let lookups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = lookups.clone();
            let (mut p, requests, server) = listing_fixture(move |id, _query, _| match id {
                "me" => (
                    200,
                    vec![],
                    r#"{"data":{"id":"U1","attributes":{}}}"#.to_string(),
                ),
                "" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"TEAM","attributes":{"name":"Team"}}]}"#.to_string(),
                ),
                "TEAM" => (403, vec![], String::new()),
                "U1" if ends_by_failing
                    && seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 =>
                {
                    (429, vec![], String::new())
                }
                "U1" => (200, vec![], r#"{"data":[{"id":"ROOT"}]}"#.to_string()),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            })
            .await;
            p.connected = true;
            p.account_id = Some("U1".into());
            p.team_id = Some("TEAM".into());
            p.keep_team_folders(
                TeamFolderSource::TeamFolders,
                vec![("T1".into(), "Docs".into())],
            );
            if ends_by_failing {
                let failed = p.connect().await;
                assert!(failed.is_err(), "{failed:?}");
                assert!(!p.is_connected());
                assert!(p.team_folders.is_empty());
                let root = p.list("/").await;
                assert!(matches!(root, Err(ProviderError::NotConnected)), "{root:?}");
            } else {
                p.disconnect().await.expect("disconnect");
            }
            p.connect().await.expect("reconnect");
            assert!(p.team_folders_unknown(), "{ends_by_failing}");
            let deleted = p.delete("/Docs/f.txt").await;
            assert!(deleted.is_err(), "{ends_by_failing}: {deleted:?}");
            assert!(
                !requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, _)| id.starts_with("PATCH")),
                "{ends_by_failing}: the private Docs/f.txt was trashed"
            );
            server.abort();
        }
    }

    /// The private space lookup refused as unauthorized (401) after the team
    /// was found: the connect fails, where it went on without My Folders.
    #[tokio::test]
    async fn a_private_space_lookup_refused_as_unauthorized_fails_the_connect() {
        let (mut p, _requests, server) = listing_fixture(|id, query, _| match id {
            "me" => (
                200,
                vec![],
                r#"{"data":{"id":"U1","attributes":{}}}"#.to_string(),
            ),
            "" => (
                200,
                vec![],
                r#"{"data":[{"id":"TEAM","attributes":{"name":"Team"}}]}"#.to_string(),
            ),
            "TEAM" if query.contains("page%5Boffset") => {
                (200, vec![], r#"{"data":[]}"#.to_string())
            }
            "U1" => (401, vec![], String::new()),
            _ => (404, vec![], String::new()),
        })
        .await;
        let connected = p.connect().await;
        server.abort();
        assert!(
            matches!(&connected, Err(ProviderError::AuthenticationFailed(m)) if m.contains("401")),
            "{connected:?}"
        );
        assert!(!p.is_connected());
    }

    /// A workspaces mapping in doubt (a team folders read answered and broke
    /// off) with `Docs` (W1), then a refresh read whole that lists only
    /// `Other`: the fresh mapping is kept and the delete meant for the
    /// workspace refused, never carried into the private `Docs/f.txt`.
    #[tokio::test]
    async fn a_delete_in_a_workspace_in_doubt_gone_since_is_refused() {
        let (mut p, requests, server) = listing_fixture(|id, query, _| match id {
            "TEAM" if query.contains("page%5Boffset") => (
                200,
                vec![],
                r#"{"data":[{"id":"T9","attributes":{"name":"Other"}}]}"#.to_string(),
            ),
            "ROOT" => (
                200,
                vec![],
                listing_json(&[("P1", "Docs", true)], Some((false, None))),
            ),
            "P1" => (
                200,
                vec![],
                listing_json(&[("F1", "f.txt", false)], Some((false, None))),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.keep_team_folders(
            TeamFolderSource::Workspaces,
            vec![("W1".into(), "Docs".into())],
        );
        p.team_folders_answered
            .store(true, std::sync::atomic::Ordering::SeqCst);
        p.team_folders_progress
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(p.kept_workspaces_in_doubt());
        let deleted = p.delete("/Docs/f.txt").await;
        server.abort();
        assert!(deleted.is_err(), "{deleted:?}");
        assert_eq!(p.team_folders, [("T9".to_string(), "Other".to_string())]);
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| id.starts_with("PATCH")),
            "the private Docs/f.txt was trashed"
        );
    }

    /// A team folder `Docs` (T1) kept from connect and gone since, the team
    /// folders listing read whole and empty and the workspaces not offered
    /// (404): the empty mapping is kept, so the delete that found T1 gone is
    /// refused and the retry resolves `/Docs` without asking the team
    /// folders again, in the private space.
    #[tokio::test]
    async fn a_whole_empty_refresh_is_kept_when_a_team_folder_is_gone() {
        let (mut p, requests, server) = listing_fixture(|id, query, _| match id {
            "TEAM" if query.contains("page%5Boffset") => {
                (200, vec![], r#"{"data":[]}"#.to_string())
            }
            "TEAM" => (404, vec![], String::new()),
            "ROOT" => (
                200,
                vec![],
                listing_json(&[("P1", "Docs", true)], Some((false, None))),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.keep_team_folders(
            TeamFolderSource::TeamFolders,
            vec![("T1".into(), "Docs".into())],
        );
        let first = p.resolve_path("/Docs").await;
        assert!(
            matches!(&first, Err(ProviderError::ServerError(m)) if m.contains("could not be confirmed")),
            "{first:?}"
        );
        assert!(p.team_folders.is_empty());
        let retried = p.resolve_path("/Docs").await;
        server.abort();
        assert_eq!(retried.expect("the private Docs"), "P1");
        let team_folder_reads = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, q)| id == "TEAM" && q.contains("page%5Boffset"))
            .count();
        assert_eq!(team_folder_reads, 1);
    }

    /// A workspace `Docs` (W1) renamed by another client before a delete in
    /// it, the team folders listing read whole without `Docs`: the fresh
    /// mapping is kept and the delete refused, never carried into the
    /// private `Docs/f.txt`.
    #[tokio::test]
    async fn a_delete_in_a_renamed_workspace_is_not_carried_into_my_folders() {
        let (mut p, requests, server) = listing_fixture(|id, query, _| match id {
            "TEAM" if query.contains("page%5Boffset") => (
                200,
                vec![],
                r#"{"data":[{"id":"T9","attributes":{"name":"Other"}}]}"#.to_string(),
            ),
            "ROOT" => (
                200,
                vec![],
                listing_json(&[("P1", "Docs", true)], Some((false, None))),
            ),
            "P1" => (
                200,
                vec![],
                listing_json(&[("F1", "f.txt", false)], Some((false, None))),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.keep_team_folders(
            TeamFolderSource::Workspaces,
            vec![("W1".into(), "Docs".into())],
        );
        PLACED.with(|placed| {
            placed
                .borrow_mut()
                .insert("W1".into(), ("Renamed".into(), "TEAM".into()))
        });
        let deleted = p.delete("/Docs/f.txt").await;
        server.abort();
        assert!(deleted.is_err(), "{deleted:?}");
        assert_eq!(p.team_folders, [("T9".to_string(), "Other".to_string())]);
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| id.starts_with("PATCH")),
            "the private Docs/f.txt was trashed"
        );
    }

    /// A workspaces mapping kept with `Docs` (W1, not confirmed by id), then
    /// a refresh where the team folders listing is whole and empty and the
    /// workspaces are refused (403): the refusal may deny the listing of
    /// workspaces that still exist, so the mapping is kept, by the
    /// confirmation as by a discovery, and the private `Docs/f.txt` is not
    /// trashed.
    #[tokio::test]
    async fn a_refusal_of_the_workspaces_does_not_clear_a_kept_workspaces_mapping() {
        let (mut p, requests, server) = listing_fixture(|id, query, _| match id {
            "TEAM" if query.contains("page%5Boffset") => {
                (200, vec![], r#"{"data":[]}"#.to_string())
            }
            "TEAM" => (403, vec![], String::new()),
            "ROOT" => (
                200,
                vec![],
                listing_json(&[("P1", "Docs", true)], Some((false, None))),
            ),
            "P1" => (
                200,
                vec![],
                listing_json(&[("F1", "f.txt", false)], Some((false, None))),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        let docs = vec![("W1".to_string(), "Docs".to_string())];
        p.keep_team_folders(TeamFolderSource::Workspaces, docs.clone());
        p.discover_team_folders("TEAM").await;
        assert_eq!(p.team_folders, docs);
        let first = p.delete("/Docs/f.txt").await;
        let second = p.delete("/Docs/f.txt").await;
        server.abort();
        assert!(first.is_err(), "{first:?}");
        assert!(second.is_err(), "{second:?}");
        assert_eq!(p.team_folders, docs);
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::Workspaces));
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| id.starts_with("PATCH")),
            "the private Docs/f.txt was trashed"
        );
    }

    /// A refresh of the team folders dropped half way (the caller gave up
    /// while the listing was read) leaves the mapping kept as it was, so a
    /// later operation never reads the team folder's name as a private
    /// folder of that name.
    #[tokio::test]
    async fn a_refresh_dropped_half_way_keeps_the_team_folders() {
        let app =
            axum::Router::new().fallback(axum::routing::any(|uri: axum::http::Uri| async move {
                match uri.path() {
                    "/workdrive/api/v1/files/T1" => (
                        axum::http::StatusCode::OK,
                        r#"{"data":{"id":"T1","attributes":{"name":"Archive","status":1}}}"#,
                    ),
                    path if path.ends_with("/teamfolders") || path.ends_with("/workspaces") => {
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        (axum::http::StatusCode::OK, r#"{"data":[]}"#)
                    }
                    _ => (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint"),
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        p.team_id = Some("TEAM".into());
        p.team_folders = vec![("T1".into(), "Docs".into())];
        p.team_folders_source = Some(TeamFolderSource::TeamFolders);
        let dropped =
            tokio::time::timeout(std::time::Duration::from_secs(2), p.resolve_path("/Docs")).await;
        server.abort();
        assert!(
            dropped.is_err(),
            "the refresh was still reading: {dropped:?}"
        );
        assert_eq!(p.team_folders, vec![("T1".into(), "Docs".into())]);
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::TeamFolders));
    }

    /// The team folders are read page by page: a `Docs` renamed away and
    /// made again on the second page is the team folder, never the private
    /// `Docs` of the same name; a second page that does not answer keeps the
    /// mapping as it was and refuses the operation.
    #[tokio::test]
    async fn a_team_folder_on_a_later_page_is_found_before_a_private_one_of_its_name() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fail = std::sync::Arc::new(AtomicBool::new(true));
        let failing = std::sync::Arc::clone(&fail);
        let (mut p, _requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            let body = match id {
                "TEAM" if query.contains("page%5Boffset%5D=0") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            serde_json::json!({ "id": format!("F{i}"),
                            "attributes": { "name": format!("Team {i}") } })
                        })
                        .collect();
                    serde_json::json!({ "data": page }).to_string()
                }
                "TEAM" if query.contains(&second) => {
                    if failing.load(Ordering::SeqCst) {
                        return (500, vec![], String::new());
                    }
                    r#"{"data":[{"id":"T2","attributes":{"name":"Docs"}}]}"#.to_string()
                }
                "TEAM" => r#"{"data":[]}"#.to_string(),
                "ROOT" => listing_json(&[("P1", "Docs", true)], Some((false, None))),
                _ => listing_json(&[], Some((false, None))),
            };
            (200, vec![], body)
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.team_folders = vec![("T1".into(), "Docs".into())];
        p.team_folders_source = Some(TeamFolderSource::TeamFolders);
        PLACED.with(|placed| {
            placed
                .borrow_mut()
                .insert("T1".into(), ("Archive".into(), "TEAM".into()))
        });
        let refused = p.resolve_path("/Docs").await;
        assert!(
            matches!(&refused, Err(ProviderError::ServerError(m)) if m.contains("could not be confirmed")),
            "{refused:?}"
        );
        assert_eq!(p.team_folders, vec![("T1".into(), "Docs".into())]);
        fail.store(false, Ordering::SeqCst);
        let found = p.resolve_path("/Docs").await;
        server.abort();
        assert_eq!(found.unwrap(), "T2");
        assert_eq!(p.team_folders.len(), TEAM_FOLDER_PAGE_LIMIT + 1);
    }

    /// At connect, a team folders listing whose second page fails is not an
    /// empty team: the private `Docs` of a team folder's name is not acted
    /// in, and the root is not listed without the team folders, until a
    /// whole listing answers; a refresh of the root then reads them again
    /// and lists them, with no other path resolved first.
    #[tokio::test]
    async fn an_initial_discovery_cut_short_refuses_the_private_fallback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fail = std::sync::Arc::new(AtomicBool::new(true));
        let failing = std::sync::Arc::clone(&fail);
        let (mut p, _requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            let body = match id {
                "TEAM" if query.contains("page%5Boffset%5D=0") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            serde_json::json!({ "id": format!("F{i}"),
                            "attributes": { "name": format!("Team {i}") } })
                        })
                        .collect();
                    serde_json::json!({ "data": page }).to_string()
                }
                "TEAM" if query.contains(&second) => {
                    if failing.load(Ordering::SeqCst) {
                        return (503, vec![], String::new());
                    }
                    r#"{"data":[{"id":"T2","attributes":{"name":"Docs"}}]}"#.to_string()
                }
                "TEAM" => r#"{"data":[]}"#.to_string(),
                "ROOT" => listing_json(&[("P1", "Docs", true)], Some((false, None))),
                _ => listing_json(&[], Some((false, None))),
            };
            (200, vec![], body)
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        assert!(p.team_folders.is_empty());
        let refused = p.resolve_path("/Docs").await;
        assert!(
            matches!(&refused, Err(ProviderError::ServerError(m)) if m.contains("could not be read")),
            "{refused:?}"
        );
        let root = p.list("/").await;
        assert!(root.is_err(), "{root:?}");
        fail.store(false, Ordering::SeqCst);
        let root = p
            .list("/")
            .await
            .expect("the root once the team folders answer");
        assert!(
            root.iter().any(|e| e.name == "Docs"
                && e.metadata.get("id").map(String::as_str) == Some("T2")),
            "{root:?}"
        );
        let found = p.resolve_path("/Docs").await;
        server.abort();
        assert_eq!(found.unwrap(), "T2");
    }

    /// A team folders discovery left unread at connect (a second page that
    /// failed, a rate limited first page, an unparsable first page, a
    /// workspaces listing whose second page failed) stays
    /// unread when a later read is refused by both listings (403 or 404 on
    /// the team folders and on the workspaces): the root is not listed and
    /// the private `Docs/f.txt` of a possible team folder's name is not
    /// trashed, where before the refusal cleared the unread state and the
    /// delete went to the private file.
    #[tokio::test]
    async fn a_later_refusal_of_both_listings_keeps_an_unread_discovery_unread() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for (first, refusal) in [
            ("cut short", 403u16),
            ("cut short", 404),
            ("rate limited", 403),
            ("rate limited", 404),
            ("unparsable", 403),
            ("unparsable", 404),
            ("workspaces cut short", 403),
            ("workspaces cut short", 404),
        ] {
            let reread = std::sync::Arc::new(AtomicBool::new(false));
            let rereading = std::sync::Arc::clone(&reread);
            let (mut p, requests, server) = listing_fixture(move |id, query, _| {
                let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
                match id {
                    "TEAM" if rereading.load(Ordering::SeqCst) => (refusal, vec![], String::new()),
                    "TEAM" if first == "rate limited" => (429, vec![], String::new()),
                    // No team folders listing, then a workspaces listing
                    // whose second page fails.
                    "TEAM" if first == "workspaces cut short" && query.contains("page%5Boffset") => {
                        (404, vec![], String::new())
                    }
                    "TEAM" if first == "workspaces cut short" && query.contains("page%5Bnext%5D=c2") => {
                        (503, vec![], String::new())
                    }
                    "TEAM" if first == "workspaces cut short" => (
                        200,
                        vec![],
                        r#"{"data":[{"id":"W1","attributes":{"name":"One"}}],"links":{"cursor":{"has_next":true,"next":"https://workdrive.zoho.com/api/v1/teams/TEAM/workspaces?page%5Bnext%5D=c2"}}}"#.to_string(),
                    ),
                    "TEAM" if first == "unparsable" && query.contains("page%5Boffset") => {
                        (200, vec![], "not json".to_string())
                    }
                    "TEAM" if query.contains("page%5Boffset%5D=0") => {
                        let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                            .map(|i| {
                                serde_json::json!({ "id": format!("F{i}"),
                                "attributes": { "name": format!("Team {i}") } })
                            })
                            .collect();
                        (200, vec![], serde_json::json!({ "data": page }).to_string())
                    }
                    "TEAM" if query.contains(&second) => (503, vec![], String::new()),
                    "TEAM" => (refusal, vec![], String::new()),
                    "ROOT" => (
                        200,
                        vec![],
                        listing_json(&[("P1", "Docs", true)], Some((false, None))),
                    ),
                    "P1" => (
                        200,
                        vec![],
                        listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                    ),
                    _ => (200, vec![], listing_json(&[], Some((false, None)))),
                }
            })
            .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            assert!(p.team_folders_unread, "{first} {refusal}");
            let asked_before = requests.lock().unwrap().len();
            reread.store(true, Ordering::SeqCst);
            let root = p.list("/").await;
            let deleted = p.delete("/Docs/f.txt").await;
            server.abort();
            assert!(root.is_err(), "{first} {refusal}: {root:?}");
            assert!(deleted.is_err(), "{first} {refusal}: {deleted:?}");
            assert!(p.team_folders_unread, "{first} {refusal}");
            let requests = requests.lock().unwrap();
            assert!(
                !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
                "{first} {refusal}: {requests:?}"
            );
            assert!(
                requests[asked_before..]
                    .iter()
                    .any(|(id, q)| id == "TEAM" && q.is_empty()),
                "{first} {refusal}: the workspaces were never asked again: {requests:?}"
            );
        }
    }

    /// A team folders listing cut short at connect, then refused (403) on
    /// the read again, or on a discovery run again, while the workspaces
    /// answer, with none or with others: the workspaces read in its place do
    /// not answer for the team folders it had begun to list, so the root is
    /// not listed and the private `Docs/f.txt` is not trashed, where before
    /// the workspaces replaced the unread listing.
    #[tokio::test]
    async fn workspaces_do_not_answer_for_a_team_folders_listing_cut_short() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for (route, workspaces) in [
            (
                "read again",
                r#"{"data":[],"links":{"cursor":{"has_next":false}}}"#,
            ),
            (
                "read again",
                r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#,
            ),
            (
                "discovered again",
                r#"{"data":[],"links":{"cursor":{"has_next":false}}}"#,
            ),
            (
                "discovered again",
                r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#,
            ),
        ] {
            let reread = std::sync::Arc::new(AtomicBool::new(false));
            let rereading = std::sync::Arc::clone(&reread);
            let (mut p, requests, server) = listing_fixture(move |id, query, _| {
                let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
                let rereading = rereading.load(Ordering::SeqCst);
                match id {
                    "TEAM" if rereading && query.contains("page%5Boffset") => {
                        (403, vec![], String::new())
                    }
                    "TEAM" if rereading => (200, vec![], workspaces.to_string()),
                    "TEAM" if query.contains("page%5Boffset%5D=0") => {
                        let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                            .map(|i| {
                                serde_json::json!({ "id": format!("F{i}"),
                                "attributes": { "name": format!("Team {i}") } })
                            })
                            .collect();
                        (200, vec![], serde_json::json!({ "data": page }).to_string())
                    }
                    "TEAM" if query.contains(&second) => (503, vec![], String::new()),
                    "TEAM" => (403, vec![], String::new()),
                    "ROOT" => (
                        200,
                        vec![],
                        listing_json(&[("P1", "Docs", true)], Some((false, None))),
                    ),
                    "P1" => (
                        200,
                        vec![],
                        listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                    ),
                    _ => (200, vec![], listing_json(&[], Some((false, None)))),
                }
            })
            .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            assert!(p.team_folders_unread, "{route} {workspaces}");
            reread.store(true, Ordering::SeqCst);
            if route == "discovered again" {
                p.discover_team_folders("TEAM").await;
                assert!(p.team_folders_unread, "{route} {workspaces}");
            }
            let root = p.list("/").await;
            let deleted = p.delete("/Docs/f.txt").await;
            server.abort();
            assert!(root.is_err(), "{route} {workspaces}: {root:?}");
            assert!(deleted.is_err(), "{route} {workspaces}: {deleted:?}");
            assert!(p.team_folders_unread, "{route} {workspaces}");
            let requests = requests.lock().unwrap();
            assert!(
                !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
                "{route} {workspaces}: {requests:?}"
            );
            assert!(
                requests.iter().any(|(id, q)| id == "TEAM" && q.is_empty()),
                "{route} {workspaces}: the workspaces were never read: {requests:?}"
            );
        }
    }

    /// A team folders discovery left unread at connect (a rate limited
    /// first page), then a read again dropped after the team folders
    /// listing named team folders and before it ended, then a read again
    /// where the team folders are refused (403) and the workspaces answer
    /// whole: the team folders the dropped read named still stand, so the
    /// root is not listed and the private `Docs/f.txt` is not trashed,
    /// where evidence kept only by a listing's error was lost with the
    /// dropped read.
    #[tokio::test]
    async fn a_read_dropped_after_team_folders_were_named_keeps_them_unread() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let step = std::sync::Arc::new(AtomicUsize::new(0));
        let stepping = std::sync::Arc::clone(&step);
        let (mut p, requests, server) = listing_fixture(move |id, query, _| {
            let step = stepping.load(Ordering::SeqCst);
            match id {
                "TEAM" if step == 0 => (429, vec![], String::new()),
                // Every page full: the listing does not end before the
                // read is dropped.
                "TEAM" if step == 1 && query.contains("page%5Boffset") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            serde_json::json!({ "id": format!("F{i}"),
                            "attributes": { "name": format!("Team {i}") } })
                        })
                        .collect();
                    (200, vec![], serde_json::json!({ "data": page }).to_string())
                }
                "TEAM" if query.contains("page%5Boffset") => (403, vec![], String::new()),
                "TEAM" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        assert!(p.team_folders_unread);
        step.store(1, Ordering::SeqCst);
        let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
        {
            let mut listing = Box::pin(p.list("/"));
            loop {
                let polled =
                    tokio::time::timeout(std::time::Duration::from_millis(2), &mut listing).await;
                assert!(polled.is_err(), "the read ended: {polled:?}");
                if requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, q)| id == "TEAM" && q.contains(&second))
                {
                    break;
                }
            }
        }
        step.store(2, Ordering::SeqCst);
        let root = p.list("/").await;
        let deleted = p.delete("/Docs/f.txt").await;
        server.abort();
        assert!(root.is_err(), "{root:?}");
        assert!(deleted.is_err(), "{deleted:?}");
        assert!(p.team_folders_unread);
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
            "{requests:?}"
        );
        assert!(
            requests.iter().any(|(id, q)| id == "TEAM" && q.is_empty()),
            "the workspaces were never read: {requests:?}"
        );
    }

    /// A team folders listing cut short at connect, then read whole with no
    /// team folder while the workspaces answer, with none or with others:
    /// the listing that broke off no longer stands, so the workspaces answer
    /// and the root is listed, where before the evidence of the listing cut
    /// short refused them on every read.
    #[tokio::test]
    async fn a_team_folders_listing_read_whole_and_empty_lets_the_workspaces_answer() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for (workspaces, names) in [
            (
                r#"{"data":[],"links":{"cursor":{"has_next":false}}}"#,
                vec![],
            ),
            (
                r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#,
                vec!["Other"],
            ),
        ] {
            let reread = std::sync::Arc::new(AtomicBool::new(false));
            let rereading = std::sync::Arc::clone(&reread);
            let (mut p, _requests, server) = listing_fixture(move |id, query, _| {
                let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
                let rereading = rereading.load(Ordering::SeqCst);
                match id {
                    "TEAM" if rereading && query.contains("page%5Boffset") => {
                        (200, vec![], r#"{"data":[]}"#.to_string())
                    }
                    "TEAM" if rereading => (200, vec![], workspaces.to_string()),
                    "TEAM" if query.contains("page%5Boffset%5D=0") => {
                        let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                            .map(|i| {
                                serde_json::json!({ "id": format!("F{i}"),
                                "attributes": { "name": format!("Team {i}") } })
                            })
                            .collect();
                        (200, vec![], serde_json::json!({ "data": page }).to_string())
                    }
                    "TEAM" if query.contains(&second) => (503, vec![], String::new()),
                    "TEAM" => (403, vec![], String::new()),
                    "ROOT" => (
                        200,
                        vec![],
                        listing_json(&[("P1", "Docs", true)], Some((false, None))),
                    ),
                    _ => (200, vec![], listing_json(&[], Some((false, None)))),
                }
            })
            .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            assert!(p.team_folders_unread, "{workspaces}");
            reread.store(true, Ordering::SeqCst);
            let root = p.list("/").await;
            server.abort();
            assert!(root.is_ok(), "{workspaces}: {root:?}");
            assert!(!p.team_folders_unread, "{workspaces}");
            let kept: Vec<&str> = p.team_folders.iter().map(|(_, n)| n.as_str()).collect();
            assert_eq!(kept, names, "{workspaces}");
        }
    }

    /// A first discovery dropped after the team folders listing named team
    /// folders and before it ended (a connect cancelled between pages),
    /// then a read where the team folders are refused (403) and the
    /// workspaces answer whole: the team folders stay unread, so the root is
    /// not listed and the private `Docs/f.txt` is not trashed, where the
    /// dropped discovery left them read as none.
    #[tokio::test]
    async fn a_first_discovery_dropped_between_pages_leaves_the_team_folders_unread() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dropped = std::sync::Arc::new(AtomicBool::new(false));
        let after_drop = std::sync::Arc::clone(&dropped);
        let (mut p, requests, server) = listing_fixture(move |id, query, _| {
            let after_drop = after_drop.load(Ordering::SeqCst);
            match id {
                // Every page full: the listing does not end before the
                // discovery is dropped.
                "TEAM" if !after_drop && query.contains("page%5Boffset") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            serde_json::json!({ "id": format!("F{i}"),
                            "attributes": { "name": format!("Team {i}") } })
                        })
                        .collect();
                    (200, vec![], serde_json::json!({ "data": page }).to_string())
                }
                "TEAM" if query.contains("page%5Boffset") => (403, vec![], String::new()),
                "TEAM" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
        {
            let mut discovery = Box::pin(p.discover_team_folders("TEAM"));
            loop {
                let polled =
                    tokio::time::timeout(std::time::Duration::from_millis(2), &mut discovery).await;
                assert!(polled.is_err(), "the discovery ended");
                if requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, q)| id == "TEAM" && q.contains(&second))
                {
                    break;
                }
            }
        }
        dropped.store(true, Ordering::SeqCst);
        assert!(p.team_folders_unread);
        let root = p.list("/").await;
        let deleted = p.delete("/Docs/f.txt").await;
        server.abort();
        assert!(root.is_err(), "{root:?}");
        assert!(deleted.is_err(), "{deleted:?}");
        assert!(p.team_folders_unread);
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
            "{requests:?}"
        );
    }

    /// A first discovery dropped before any answer arrived, then a read
    /// where neither listing is offered (404): the refusal answers, the team
    /// has no team folders and the root is listed, where a discovery dropped
    /// that early left the root unread for good.
    #[tokio::test]
    async fn a_first_discovery_dropped_before_any_answer_is_settled_by_a_refusal() {
        let (mut p, requests, server) = listing_fixture(|id, _query, _| match id {
            "TEAM" => (404, vec![], String::new()),
            "ROOT" => (
                200,
                vec![],
                listing_json(&[("P1", "Docs", true)], Some((false, None))),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        {
            // One poll: the first request is sent, no answer is read.
            let mut discovery = Box::pin(p.discover_team_folders("TEAM"));
            let polled = tokio::time::timeout(std::time::Duration::ZERO, &mut discovery).await;
            assert!(polled.is_err(), "the discovery ended");
        }
        assert!(p.team_folders_unread);
        assert!(
            !requests.lock().unwrap().iter().any(|(id, _)| id == "ROOT"),
            "the root was read before the drop"
        );
        let root = p.list("/").await;
        server.abort();
        assert!(root.is_ok(), "{root:?}");
        assert!(!p.team_folders_unread);
    }

    /// A workspaces mapping kept from connect (no team folders listing),
    /// then a discovery whose team folders listing names team folders and
    /// breaks off: the workspaces kept no longer rule out a team folder, so
    /// the root is not listed and the private `Docs/f.txt` is not trashed
    /// while the team folders stay unread, where before the cached
    /// workspaces read `Docs` as private. A later read that finds the team
    /// folders listing whole and empty does not restore them before the
    /// workspaces are read whole too: then they answer again.
    #[tokio::test]
    async fn a_kept_workspaces_mapping_does_not_rule_out_team_folders_named_since() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let named = std::sync::Arc::new(AtomicBool::new(false));
        let naming = std::sync::Arc::clone(&named);
        let phase = std::sync::Arc::new(AtomicUsize::new(0));
        let phasing = std::sync::Arc::clone(&phase);
        let (mut p, requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            let naming = naming.load(Ordering::SeqCst);
            let phase = phasing.load(Ordering::SeqCst);
            match id {
                "TEAM" if phase > 0 && query.contains("page%5Boffset") => {
                    (200, vec![], r#"{"data":[]}"#.to_string())
                }
                "TEAM" if phase == 1 && query.contains("page%5Bnext%5D=c2") => {
                    (503, vec![], String::new())
                }
                "TEAM" if phase == 1 => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":true,"next":"https://workdrive.zoho.com/api/v1/teams/TEAM/workspaces?page%5Bnext%5D=c2"}}}"#.to_string(),
                ),
                "TEAM" if !naming && query.contains("page%5Boffset") => {
                    (404, vec![], String::new())
                }
                "TEAM" if naming && query.contains("page%5Boffset%5D=0") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            serde_json::json!({ "id": format!("F{i}"),
                            "attributes": { "name": if i == 0 { "Docs".to_string() } else { format!("Team {i}") } } })
                        })
                        .collect();
                    (200, vec![], serde_json::json!({ "data": page }).to_string())
                }
                "TEAM" if query.contains(&second) => (503, vec![], String::new()),
                "TEAM" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::Workspaces));
        assert!(!p.team_folders_unread);
        named.store(true, Ordering::SeqCst);
        p.discover_team_folders("TEAM").await;
        let root = p.list("/").await;
        let deleted = p.delete("/Docs/f.txt").await;
        assert!(root.is_err(), "{root:?}");
        assert!(deleted.is_err(), "{deleted:?}");
        // The team folders listing read whole and empty, the workspaces cut
        // short: the kept workspaces stay in doubt.
        phase.store(1, Ordering::SeqCst);
        let root = p.list("/").await;
        let deleted = p.delete("/Docs/f.txt").await;
        assert!(root.is_err(), "{root:?}");
        assert!(deleted.is_err(), "{deleted:?}");
        // Read whole and empty, the workspaces whole: they answer again.
        phase.store(2, Ordering::SeqCst);
        let root = p.list("/").await;
        server.abort();
        assert!(root.is_ok(), "{root:?}");
        assert!(!p.team_folders_unknown());
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
            "{requests:?}"
        );
    }

    /// A first discovery with no team folders listing, dropped while the
    /// workspaces were being paged after the first named `Docs` (or after
    /// empty pages that each said more follow), then a read where neither
    /// listing is offered (404): the workspaces had more to say, so the
    /// refusal does not say the team has none, the root is not listed and
    /// the private `Docs/f.txt` is not trashed.
    #[tokio::test]
    async fn a_discovery_dropped_while_paging_the_workspaces_is_not_settled_by_a_refusal() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for empty_pages in [false, true] {
            let dropped = std::sync::Arc::new(AtomicBool::new(false));
            let after_drop = std::sync::Arc::clone(&dropped);
            let (mut p, requests, server) = listing_fixture(move |id, query, _| {
            let after_drop = after_drop.load(Ordering::SeqCst);
            match id {
                "TEAM" if after_drop || query.contains("page%5Boffset") => {
                    (404, vec![], String::new())
                }
                // A page of one workspace each, every one with a next: the
                // listing does not end before the discovery is dropped.
                "TEAM" => {
                    let n: usize = query
                        .rsplit("page%5Bnext%5D=c")
                        .next()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(1);
                    let name = if n == 1 { "Docs".to_string() } else { format!("W{n}") };
                    let data = if empty_pages {
                        serde_json::json!([])
                    } else {
                        serde_json::json!([{ "id": format!("W{n}"), "attributes": { "name": name } }])
                    };
                    (
                        200,
                        vec![],
                        serde_json::json!({
                            "data": data,
                            "links": { "cursor": { "has_next": true,
                                "next": format!("https://workdrive.zoho.com/api/v1/teams/TEAM/workspaces?page%5Bnext%5D=c{}", n + 1) } }
                        })
                        .to_string(),
                    )
                }
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            {
                let mut discovery = Box::pin(p.discover_team_folders("TEAM"));
                loop {
                    let polled =
                        tokio::time::timeout(std::time::Duration::from_millis(2), &mut discovery)
                            .await;
                    assert!(polled.is_err(), "the discovery ended");
                    if requests
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(id, q)| id == "TEAM" && q.contains("page%5Bnext%5D=c2"))
                    {
                        break;
                    }
                }
            }
            dropped.store(true, Ordering::SeqCst);
            let root = p.list("/").await;
            let deleted = p.delete("/Docs/f.txt").await;
            server.abort();
            assert!(root.is_err(), "empty pages {empty_pages}: {root:?}");
            assert!(deleted.is_err(), "empty pages {empty_pages}: {deleted:?}");
            assert!(p.team_folders_unread, "empty pages {empty_pages}");
            let requests = requests.lock().unwrap();
            assert!(
                !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
                "empty pages {empty_pages}: {requests:?}"
            );
        }
    }

    /// A team folders mapping kept from connect without `Docs`, then a
    /// refresh whose team folders listing names `Docs` and breaks off: the
    /// mapping kept no longer rules `Docs` out, so `Docs/f.txt` is not trashed
    /// in the private space while the team folders stay unread; read whole
    /// again, `Docs` is the team folder T0.
    #[tokio::test]
    async fn a_kept_team_folders_mapping_does_not_rule_out_one_named_since() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let phase = std::sync::Arc::new(AtomicUsize::new(0));
        let phasing = std::sync::Arc::clone(&phase);
        let (mut p, requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            let phase = phasing.load(Ordering::SeqCst);
            match id {
                "TEAM" if phase == 0 => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"T9","attributes":{"name":"Alpha"}}]}"#.to_string(),
                ),
                "TEAM" if query.contains("page%5Boffset%5D=0") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            let name = if i == 0 { "Docs".to_string() } else { format!("Team {i}") };
                            serde_json::json!({ "id": format!("T{i}"), "attributes": { "name": name } })
                        })
                        .collect();
                    (200, vec![], serde_json::json!({ "data": page }).to_string())
                }
                "TEAM" if phase == 1 && query.contains(&second) => (503, vec![], String::new()),
                "TEAM" if query.contains(&second) => (200, vec![], r#"{"data":[]}"#.to_string()),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::TeamFolders));
        phase.store(1, Ordering::SeqCst);
        p.discover_team_folders("TEAM").await;
        let deleted = p.delete("/Docs/f.txt").await;
        assert!(deleted.is_err(), "{deleted:?}");
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| id.starts_with("PATCH")),
            "the private Docs/f.txt was trashed"
        );
        phase.store(2, Ordering::SeqCst);
        let root = p.list("/").await;
        server.abort();
        assert!(root.is_ok(), "{root:?}");
        assert!(!p.team_folders_unknown());
        assert!(p
            .team_folders
            .iter()
            .any(|(id, name)| id == "T0" && name == "Docs"));
    }

    /// A first discovery dropped after a listing answered 200 and before its
    /// body arrived (the team folders listing, or the workspaces after the
    /// team folders were not offered), then a read where neither listing is
    /// offered (404): the answer dropped may have named entries, so the
    /// refusal does not settle the team as having none and the private
    /// `Docs/f.txt` is not trashed.
    #[tokio::test]
    async fn a_discovery_dropped_while_a_body_is_read_is_not_settled_by_a_refusal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for held in ["teamfolders", "workspaces"] {
            let (mut p, requests, server) = listing_fixture(|id, _query, _| match id {
                "TEAM" => (404, vec![], String::new()),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            })
            .await;
            // A server that answers the held listing's headers and holds its
            // body; the other listing is not offered.
            let holder = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let holder_addr = holder.local_addr().unwrap();
            let headers_sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let sent = std::sync::Arc::clone(&headers_sent);
            let holding = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = holder.accept().await else {
                        return;
                    };
                    let sent = std::sync::Arc::clone(&sent);
                    tokio::spawn(async move {
                        let mut request = Vec::new();
                        let mut buf = [0u8; 4096];
                        loop {
                            let n = socket.read(&mut buf).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            request.extend_from_slice(&buf[..n]);
                            while let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                let head = String::from_utf8_lossy(&request[..end]).to_string();
                                request.drain(..end + 4);
                                let answer: &[u8] = if head.contains(held) {
                                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100000\r\n\r\n{\"data\":["
                                } else {
                                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"
                                };
                                if socket.write_all(answer).await.is_err() {
                                    return;
                                }
                                if head.contains(held) {
                                    sent.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                        }
                    });
                }
            });
            let fixture = p.endpoint_override.replace(format!("http://{holder_addr}"));
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            {
                let mut discovery = Box::pin(p.discover_team_folders("TEAM"));
                let mut after_headers = 0;
                loop {
                    let polled =
                        tokio::time::timeout(std::time::Duration::from_millis(2), &mut discovery)
                            .await;
                    assert!(polled.is_err(), "{held}: the discovery ended");
                    if after_headers > 0 || headers_sent.load(std::sync::atomic::Ordering::SeqCst) {
                        after_headers += 1;
                    }
                    // A few polls after the headers: the body is being read.
                    if after_headers > 5 {
                        break;
                    }
                }
            }
            holding.abort();
            p.endpoint_override = fixture;
            let root = p.list("/").await;
            let deleted = p.delete("/Docs/f.txt").await;
            server.abort();
            assert!(root.is_err(), "{held}: {root:?}");
            assert!(deleted.is_err(), "{held}: {deleted:?}");
            assert!(p.team_folders_unread, "{held}");
            let requests = requests.lock().unwrap();
            assert!(
                !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
                "{held}: {requests:?}"
            );
        }
    }

    /// A team folders listing cut short at connect, then read whole and
    /// empty while the workspaces are not offered (404): the team has no
    /// team folders, an answer, so the root is listed, where the refusal of
    /// the workspaces dropped the whole listing and the root stayed unread.
    #[tokio::test]
    async fn a_whole_empty_team_folders_listing_answers_when_workspaces_are_not_offered() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let reread = std::sync::Arc::new(AtomicBool::new(false));
        let rereading = std::sync::Arc::clone(&reread);
        let (mut p, _requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            let rereading = rereading.load(Ordering::SeqCst);
            match id {
                "TEAM" if rereading && query.contains("page%5Boffset") => {
                    (200, vec![], r#"{"data":[]}"#.to_string())
                }
                "TEAM" if query.contains("page%5Boffset%5D=0") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            serde_json::json!({ "id": format!("F{i}"),
                            "attributes": { "name": format!("Team {i}") } })
                        })
                        .collect();
                    (200, vec![], serde_json::json!({ "data": page }).to_string())
                }
                "TEAM" if query.contains(&second) => (503, vec![], String::new()),
                "TEAM" => (404, vec![], String::new()),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        assert!(p.team_folders_unread);
        reread.store(true, Ordering::SeqCst);
        let root = p.list("/").await;
        server.abort();
        assert!(root.is_ok(), "{root:?}");
        assert!(!p.team_folders_unknown());
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::TeamFolders));
        assert!(p.team_folders.is_empty());
    }

    /// A team folders page answered (200) whose body could not be read (it
    /// does not parse, or passes the cap), then a read where the team
    /// folders are not offered (404) and the workspaces answer whole: the
    /// answer not read may have listed team folders, so the workspaces do not
    /// answer, the root is not listed and the private `Docs/f.txt` is not
    /// trashed, where a page that named no entry before breaking off let the
    /// workspaces replace it.
    #[tokio::test]
    async fn workspaces_do_not_answer_for_a_team_folders_answer_whose_body_was_not_read() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for unread in ["unparsable", "oversized"] {
            let reread = std::sync::Arc::new(AtomicBool::new(false));
            let rereading = std::sync::Arc::clone(&reread);
            let (mut p, requests, server) = listing_fixture(move |id, query, _| {
                let rereading = rereading.load(Ordering::SeqCst);
                match id {
                    "TEAM" if !rereading && query.contains("page%5Boffset") => {
                        let body = if unread == "unparsable" {
                            "not json".to_string()
                        } else {
                            format!(
                                r#"{{"data":[],"pad":"{}"}}"#,
                                "x".repeat(super::super::VERSION_LISTING_MAX_BYTES as usize + 1)
                            )
                        };
                        (200, vec![], body)
                    }
                    "TEAM" if query.contains("page%5Boffset") => (404, vec![], String::new()),
                    "TEAM" => (
                        200,
                        vec![],
                        r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                    ),
                    "ROOT" => (
                        200,
                        vec![],
                        listing_json(&[("P1", "Docs", true)], Some((false, None))),
                    ),
                    "P1" => (
                        200,
                        vec![],
                        listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                    ),
                    _ => (200, vec![], listing_json(&[], Some((false, None)))),
                }
            })
            .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            assert!(p.team_folders_unread, "{unread}");
            reread.store(true, Ordering::SeqCst);
            let root = p.list("/").await;
            let deleted = p.delete("/Docs/f.txt").await;
            server.abort();
            assert!(root.is_err(), "{unread}: {root:?}");
            assert!(deleted.is_err(), "{unread}: {deleted:?}");
            let requests = requests.lock().unwrap();
            assert!(
                !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
                "{unread}: {requests:?}"
            );
        }
    }

    /// A workspaces mapping kept from connect without `Docs`, then a refresh
    /// whose workspaces listing names `Docs` and breaks off on its second
    /// page: the mapping kept no longer rules `Docs` out, so `Docs/f.txt` is
    /// not trashed in the private space; read whole again, `Docs` is the
    /// workspace W1.
    #[tokio::test]
    async fn a_kept_workspaces_mapping_does_not_rule_out_a_workspace_named_since() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let phase = std::sync::Arc::new(AtomicUsize::new(0));
        let phasing = std::sync::Arc::clone(&phase);
        let (mut p, requests, server) = listing_fixture(move |id, query, _| {
            let phase = phasing.load(Ordering::SeqCst);
            match id {
                "TEAM" if query.contains("page%5Boffset") => (404, vec![], String::new()),
                "TEAM" if phase == 0 => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W9","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "TEAM" if query.contains("page%5Bnext%5D=c2") && phase == 1 => {
                    (503, vec![], String::new())
                }
                "TEAM" if query.contains("page%5Bnext%5D=c2") => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W2","attributes":{"name":"Two"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "TEAM" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W1","attributes":{"name":"Docs"}}],"links":{"cursor":{"has_next":true,"next":"https://workdrive.zoho.com/api/v1/teams/TEAM/workspaces?page%5Bnext%5D=c2"}}}"#.to_string(),
                ),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        assert_eq!(p.team_folders, [("W9".to_string(), "Other".to_string())]);
        phase.store(1, Ordering::SeqCst);
        p.discover_team_folders("TEAM").await;
        let deleted = p.delete("/Docs/f.txt").await;
        assert!(deleted.is_err(), "{deleted:?}");
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| id.starts_with("PATCH")),
            "the private Docs/f.txt was trashed"
        );
        phase.store(2, Ordering::SeqCst);
        let root = p.list("/").await;
        server.abort();
        assert!(root.is_ok(), "{root:?}");
        assert!(!p.team_folders_unknown());
        assert!(p
            .team_folders
            .iter()
            .any(|(id, name)| id == "W1" && name == "Docs"));
    }

    /// A team folder `Docs` (T1) kept from connect and gone since, then a
    /// refresh that finds the team folders listing whole and empty and a
    /// workspace `Docs` (W1) in the workspaces read whole: the workspace
    /// replaces it and `/Docs` is listed from W1, where the change of listing
    /// refused the replacement on every read. Without a team folders answer
    /// (503) the replacement is refused.
    #[tokio::test]
    async fn a_workspace_replaces_a_gone_team_folder_when_the_team_folders_answer_none() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for answering in [true, false] {
            let phase = std::sync::Arc::new(AtomicUsize::new(0));
            let phasing = std::sync::Arc::clone(&phase);
            let (mut p, requests, server) = listing_fixture(move |id, query, _| {
                let phase = phasing.load(Ordering::SeqCst);
                match id {
                    "TEAM" if phase == 0 && query.contains("page%5Boffset") => (
                        200,
                        vec![],
                        r#"{"data":[{"id":"T1","attributes":{"name":"Docs"}}]}"#.to_string(),
                    ),
                    "TEAM" if query.contains("page%5Boffset") && answering => {
                        (200, vec![], r#"{"data":[]}"#.to_string())
                    }
                    "TEAM" if query.contains("page%5Boffset") => (503, vec![], String::new()),
                    "TEAM" => (
                        200,
                        vec![],
                        r#"{"data":[{"id":"W1","attributes":{"name":"Docs"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                    ),
                    "W1" => (
                        200,
                        vec![],
                        listing_json(&[("WF", "f.txt", false)], Some((false, None))),
                    ),
                    _ => (200, vec![], listing_json(&[], Some((false, None)))),
                }
            })
            .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            assert_eq!(p.team_folders, [("T1".to_string(), "Docs".to_string())]);
            // T1 is gone: read by its id, WorkDrive no longer has it.
            PLACED.with(|placed| placed.borrow_mut().remove("T1"));
            phase.store(1, Ordering::SeqCst);
            let listed = p.list("/Docs").await;
            server.abort();
            if answering {
                let names: Vec<String> = listed
                    .expect("Docs from the workspace")
                    .into_iter()
                    .map(|e| e.name)
                    .collect();
                assert_eq!(names, ["f.txt"]);
                assert!(p
                    .team_folders
                    .iter()
                    .any(|(id, name)| id == "W1" && name == "Docs"));
            } else {
                assert!(listed.is_err(), "{listed:?}");
                assert!(
                    !requests.lock().unwrap().iter().any(|(id, _)| id == "W1"),
                    "W1 was listed without a team folders answer"
                );
            }
        }
    }

    /// A privatespace lookup that finds none leaves no private root: the root
    /// of the account or team read before is not kept as this one's.
    #[tokio::test]
    async fn a_privatespace_lookup_that_finds_none_keeps_no_earlier_root() {
        let (mut p, _requests, server) =
            listing_fixture(|_id, _query, _| (404, vec![], String::new())).await;
        p.privatespace_id = Some("EARLIER".into());
        let found = p.discover_privatespace("USER").await;
        server.abort();
        assert!(matches!(found, Ok(false)), "{found:?}");
        assert!(p.privatespace_id.is_none());
    }

    /// A successful lookup whose body is cut short, empty or no listing is
    /// no answer either: an error, never "no private space", which made the
    /// team id the root. A listing of none is no private space.
    #[tokio::test]
    async fn a_privatespace_answer_that_is_no_listing_is_an_error() {
        let cases: [(&str, bool); 3] = [
            (r#"{"data":[{"id":"fmip9"#, false),
            ("", false),
            (r#"{"data":[]}"#, true),
        ];
        for (body, none) in cases {
            let (mut p, _requests, server) =
                listing_fixture(move |_id, _query, _| (200, vec![], body.to_string())).await;
            p.privatespace_id = Some("EARLIER".into());
            let found = p.discover_privatespace("USER").await;
            server.abort();
            if none {
                assert!(matches!(found, Ok(false)), "{body}: {found:?}");
            } else {
                assert!(
                    matches!(&found, Err(e) if e.to_string().contains("try again")),
                    "{body}: {found:?}"
                );
            }
            assert!(p.privatespace_id.is_none(), "{body}");
        }
        // A body cut short: the answer names 4096 bytes and the connection
        // closes after 9 (axum refuses to send that, a bare socket does).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cut = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 8192];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                          content-length: 4096\r\n\r\n{\"data\":[",
                    )
                    .await;
            }
        });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("EARLIER".into());
        let found = p.discover_privatespace("USER").await;
        cut.abort();
        assert!(
            matches!(&found, Err(ProviderError::ConnectionFailed(m)) if m.contains("try again")),
            "{found:?}"
        );
        assert!(p.privatespace_id.is_none());
    }

    /// A privatespace lookup that is rate limited or meets a server error is
    /// no answer: the connect fails and can be tried again, where it went on
    /// without the private space.
    #[tokio::test]
    async fn a_privatespace_lookup_without_an_answer_is_an_error() {
        for status in [429, 503] {
            let (mut p, _requests, server) =
                listing_fixture(move |_id, _query, _| (status, vec![], String::new())).await;
            let found = p.discover_privatespace("USER").await;
            server.abort();
            assert!(
                matches!(&found, Err(ProviderError::ServerError(m)) if m.contains("try again")),
                "{status}: {found:?}"
            );
        }
    }

    /// A workspace `Docs` (W1) kept from connect, then a team folders
    /// listing that names a team folder `Docs` and breaks off: the kept
    /// `Docs` is not known to be the one the path names, so `Docs/f.txt` is
    /// not trashed in the workspace, where the kept name was acted in.
    #[tokio::test]
    async fn a_workspace_in_doubt_is_not_acted_in_under_a_team_folder_of_its_name() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let named = std::sync::Arc::new(AtomicBool::new(false));
        let naming = std::sync::Arc::clone(&named);
        let (mut p, requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            let naming = naming.load(Ordering::SeqCst);
            match id {
                "TEAM" if !naming && query.contains("page%5Boffset") => {
                    (404, vec![], String::new())
                }
                "TEAM" if naming && query.contains("page%5Boffset%5D=0") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            let name = if i == 0 { "Docs".to_string() } else { format!("Team {i}") };
                            serde_json::json!({ "id": format!("T{i}"), "attributes": { "name": name } })
                        })
                        .collect();
                    (200, vec![], serde_json::json!({ "data": page }).to_string())
                }
                "TEAM" if query.contains(&second) => (503, vec![], String::new()),
                "TEAM" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W1","attributes":{"name":"Docs"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "W1" => (
                    200,
                    vec![],
                    listing_json(&[("WF", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.team_id = Some("TEAM".into());
        p.discover_team_folders("TEAM").await;
        assert_eq!(p.team_folders, [("W1".to_string(), "Docs".to_string())]);
        named.store(true, Ordering::SeqCst);
        p.discover_team_folders("TEAM").await;
        let deleted = p.delete("/Docs/f.txt").await;
        server.abort();
        assert!(deleted.is_err(), "{deleted:?}");
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
            "{requests:?}"
        );
    }

    /// Team A's team folders listing names team folders and breaks off, the
    /// provider disconnects (or a retry discovers another team without a
    /// disconnect), and team B offers no team folders listing (404) but its
    /// workspaces whole: B's workspaces answer, so its root is listed, where
    /// A's evidence refused them.
    #[tokio::test]
    async fn a_disconnect_forgets_what_discovery_learned_of_the_team() {
        for disconnect in [true, false] {
            let (mut p, _requests, server) = listing_fixture(move |id, query, _| {
            let second = format!("page%5Boffset%5D={TEAM_FOLDER_PAGE_LIMIT}");
            match id {
                "TEAM" if query.contains("page%5Boffset%5D=0") => {
                    let page: Vec<serde_json::Value> = (0..TEAM_FOLDER_PAGE_LIMIT)
                        .map(|i| {
                            serde_json::json!({ "id": format!("F{i}"),
                            "attributes": { "name": format!("Team {i}") } })
                        })
                        .collect();
                    (200, vec![], serde_json::json!({ "data": page }).to_string())
                }
                "TEAM" if query.contains(&second) => (503, vec![], String::new()),
                "TEAMB" if query.contains("page%5Boffset") => (404, vec![], String::new()),
                "TEAMB" => (
                    200,
                    vec![],
                    r#"{"data":[{"id":"W1","attributes":{"name":"Other"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                ),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            }
        })
        .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            assert!(p.team_folders_unread);
            if disconnect {
                p.disconnect().await.expect("disconnect");
                // Forgotten by the disconnect itself, before any other team.
                assert!(!p.team_folders_unread);
                assert!(!p.team_folders_discovery_open);
                assert!(p.team_folders_source.is_none());
                assert!(p.team_folders_team.is_none());
                assert!(!p
                    .team_folders_answered
                    .load(std::sync::atomic::Ordering::SeqCst));
                assert!(!p
                    .team_folders_progress
                    .load(std::sync::atomic::Ordering::SeqCst));
            }
            // Connected again, to another team.
            p.connected = true;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAMB".into());
            p.discover_team_folders("TEAMB").await;
            assert!(!p.team_folders_unread, "disconnect {disconnect}");
            let root = p.list("/").await;
            server.abort();
            assert!(root.is_ok(), "disconnect {disconnect}: {root:?}");
            let kept: Vec<&str> = p.team_folders.iter().map(|(_, n)| n.as_str()).collect();
            assert_eq!(kept, ["Other"], "disconnect {disconnect}");
        }
    }

    /// No team folders listing and a workspaces listing cut short at
    /// connect, then a read again whose team folders request gets no page
    /// (429, 503), then one where the team folders are not offered (404)
    /// and the workspaces answer whole: the request that got no page showed
    /// no team folder, so the workspaces answer and the root is listed,
    /// where before it was recorded as a team folders listing that broke off
    /// and every later read refused the workspaces.
    #[tokio::test]
    async fn a_team_folders_request_without_a_page_leaves_the_workspaces_to_answer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for no_page in [429, 503] {
            let step = std::sync::Arc::new(AtomicUsize::new(0));
            let stepping = std::sync::Arc::clone(&step);
            let (mut p, _requests, server) = listing_fixture(move |id, query, _| {
                let step = stepping.load(Ordering::SeqCst);
                match id {
                    "TEAM" if step == 1 && query.contains("page%5Boffset") => {
                        (no_page, vec![], String::new())
                    }
                    "TEAM" if query.contains("page%5Boffset") => (404, vec![], String::new()),
                    "TEAM" if step == 0 && query.contains("page%5Bnext%5D=c2") => {
                        (503, vec![], String::new())
                    }
                    "TEAM" if step == 0 => (
                        200,
                        vec![],
                        r#"{"data":[{"id":"W1","attributes":{"name":"One"}}],"links":{"cursor":{"has_next":true,"next":"https://workdrive.zoho.com/api/v1/teams/TEAM/workspaces?page%5Bnext%5D=c2"}}}"#.to_string(),
                    ),
                    "TEAM" => (
                        200,
                        vec![],
                        r#"{"data":[{"id":"W1","attributes":{"name":"One"}},{"id":"W2","attributes":{"name":"Two"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
                    ),
                    "ROOT" => (
                        200,
                        vec![],
                        listing_json(&[("P1", "Docs", true)], Some((false, None))),
                    ),
                    _ => (200, vec![], listing_json(&[], Some((false, None)))),
                }
            })
            .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            assert!(p.team_folders_unread, "{no_page}");
            step.store(1, Ordering::SeqCst);
            let without_a_page = p.list("/").await;
            assert!(without_a_page.is_err(), "{no_page}: {without_a_page:?}");
            assert!(p.team_folders_unread, "{no_page}");
            step.store(2, Ordering::SeqCst);
            let root = p.list("/").await;
            server.abort();
            assert!(root.is_ok(), "{no_page}: {root:?}");
            assert!(!p.team_folders_unread, "{no_page}");
            let names: Vec<&str> = p.team_folders.iter().map(|(_, n)| n.as_str()).collect();
            assert_eq!(names, ["One", "Two"], "{no_page}");
        }
    }

    /// A first team folders page that is rate limited, refused for its
    /// token, a server error or unparsable is no answer: discovery stays
    /// unread and the private `Docs/f.txt` of a team folder's name is not
    /// trashed, where before a 429 or an unparsable page fell back to the
    /// workspaces and, with those rate limited too, to an empty team.
    #[tokio::test]
    async fn a_first_team_folders_page_without_an_answer_keeps_the_team_unread() {
        for (status, body) in [(429, ""), (401, ""), (502, ""), (200, "not json")] {
            let (mut p, requests, server) = listing_fixture(move |id, query, _| match id {
                "TEAM" if query.contains("page%5Boffset") => (status, vec![], body.to_string()),
                "TEAM" => (429, vec![], String::new()),
                "ROOT" => (
                    200,
                    vec![],
                    listing_json(&[("P1", "Docs", true)], Some((false, None))),
                ),
                "P1" => (
                    200,
                    vec![],
                    listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                ),
                _ => (200, vec![], listing_json(&[], Some((false, None)))),
            })
            .await;
            p.privatespace_id = Some("ROOT".into());
            p.team_id = Some("TEAM".into());
            p.discover_team_folders("TEAM").await;
            let deleted = p.delete("/Docs/f.txt").await;
            server.abort();
            assert!(deleted.is_err(), "{status}: {deleted:?}");
            let requests = requests.lock().unwrap();
            assert!(
                !requests.iter().any(|(id, _)| id.starts_with("PATCH")),
                "{status}: {requests:?}"
            );
            assert!(
                !requests.iter().any(|(id, q)| id == "TEAM" && q.is_empty()),
                "{status}: the workspaces were read: {requests:?}"
            );
        }
    }

    /// A request that gets no answer reports the transport failure without
    /// its URL, which names the team: the error a caller shows or logs
    /// carries neither the server nor the path.
    #[tokio::test]
    async fn a_request_without_an_answer_does_not_name_its_url() {
        let (mut p, _requests, server) =
            listing_fixture(|_, _, _| (200, vec![], String::new())).await;
        server.abort();
        let _ = server.await;
        p.team_id = Some("TEAM-SENTINEL".into());
        let refused = p.storage_info().await;
        let shown = format!("{refused:?}");
        assert!(refused.is_err(), "{shown}");
        for part in ["TEAM-SENTINEL", "127.0.0.1", "http://", "/teams/"] {
            assert!(!shown.contains(part), "{part}: {shown}");
        }
    }

    /// A share link answer holds the link and can echo the password sent:
    /// neither reaches the log, on success or refusal, where before the
    /// whole answer was logged, nor the error of a refusal or of an answer
    /// without its link.
    #[test]
    fn a_share_link_answer_is_not_logged() {
        // Alone in a child process: no other test's subscriber can
        // decide these callsites' interest first.
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::zoho_workdrive::tests::a_share_link_answer_is_not_logged",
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
            for (status, linked) in [(200u16, true), (400, true), (200, false)] {
                let (mut p, _requests, server) = listing_fixture(move |id, _, _| match id {
                    "ROOT" => (
                        200,
                        vec![],
                        listing_json(&[("F1", "f.txt", false)], Some((false, None))),
                    ),
                    _ if linked => (
                        status,
                        vec![],
                        r#"{"data":{"attributes":{"link":"https://workdrive.zoho.com/LINK-SECRET","password_text":"ECHO-PW"}}}"#
                            .to_string(),
                    ),
                    _ => (
                        status,
                        vec![],
                        r#"{"data":{"attributes":{"note":"LINK-SECRET","password_text":"ECHO-PW"}}}"#
                            .to_string(),
                    ),
                })
                .await;
                p.privatespace_id = Some("ROOT".into());
                let capture = Capture::default();
                let subscriber = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::DEBUG)
                    .with_writer(capture.clone())
                    .finish();
                let _guard = crate::log_capture::set_default(subscriber);
                let options = ShareLinkOptions {
                    password: Some("ECHO-PW".into()),
                    ..Default::default()
                };
                let outcome = p.create_share_link("/f.txt", options).await;
                server.abort();
                let logged = String::from_utf8_lossy(&capture.0.lock().unwrap()).to_string();
                assert_eq!(outcome.is_ok(), status == 200 && linked, "{outcome:?}");
                assert!(logged.contains("share link"), "{logged}");
                let refused = outcome.err().map(|e| e.to_string()).unwrap_or_default();
                for secret in ["LINK-SECRET", "ECHO-PW"] {
                    assert!(!logged.contains(secret), "{status}: {logged}");
                    assert!(!refused.contains(secret), "{status}: {refused}");
                }
            }
            });
    }

    /// A team folders page past the per-page cap is no answer, even when it
    /// parses: the team folders kept stay as they were, and a complete
    /// listing then replaces them.
    #[tokio::test]
    async fn an_oversized_team_folders_page_keeps_the_team_folders() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let oversized = std::sync::Arc::new(AtomicBool::new(true));
        let big = std::sync::Arc::clone(&oversized);
        let (mut p, _requests, server) = listing_fixture(move |id, query, _| match id {
            "TEAM" if query.contains("page%5Boffset%5D=0") && big.load(Ordering::SeqCst) => (
                200,
                vec![],
                // A whole, parsable page, past the cap only by its padding:
                // without the cap it would replace the team folders.
                format!(
                    r#"{{"data":[{{"id":"T9","attributes":{{"name":"Huge"}}}}],"pad":"{}"}}"#,
                    "x".repeat(super::super::VERSION_LISTING_MAX_BYTES as usize + 1)
                ),
            ),
            "TEAM" if query.contains("page%5Boffset%5D=0") => (
                200,
                vec![],
                r#"{"data":[{"id":"T2","attributes":{"name":"New"}}]}"#.to_string(),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.team_folders = vec![("T1".into(), "Docs".into())];
        p.team_folders_source = Some(TeamFolderSource::TeamFolders);
        p.discover_team_folders("TEAM").await;
        assert_eq!(p.team_folders, vec![("T1".into(), "Docs".into())]);
        oversized.store(false, Ordering::SeqCst);
        p.discover_team_folders("TEAM").await;
        server.abort();
        assert_eq!(p.team_folders, vec![("T2".into(), "New".into())]);
    }

    /// The workspaces fallback reads every page by its cursor: a workspace
    /// on the second page is a team folder, where before only the first
    /// page was read and its name could resolve to a private folder.
    #[tokio::test]
    async fn the_workspaces_fallback_reads_every_page() {
        let (mut p, _requests, server) = listing_fixture(|id, query, _| match id {
            "TEAM" if query.contains("page%5Boffset") => (404, vec![], String::new()),
            "TEAM" if query.contains("page%5Bnext%5D=c2") => (
                200,
                vec![],
                r#"{"data":[{"id":"W2","attributes":{"name":"Two"}}],"links":{"cursor":{"has_next":false}}}"#.to_string(),
            ),
            "TEAM" => (
                200,
                vec![],
                r#"{"data":[{"id":"W1","attributes":{"name":"One"}}],"links":{"cursor":{"has_next":true,"next":"https://workdrive.zoho.com/api/v1/teams/TEAM/workspaces?page%5Bnext%5D=c2"}}}"#.to_string(),
            ),
            // A private folder of the second workspace's name.
            "ROOT" => (
                200,
                vec![],
                listing_json(&[("P2", "Two", true)], Some((false, None))),
            ),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.privatespace_id = Some("ROOT".into());
        p.discover_team_folders("TEAM").await;
        let two = p.resolve_path("/Two").await;
        server.abort();
        assert_eq!(
            two.unwrap(),
            "W2",
            "the private Two was taken for the workspace"
        );
        assert_eq!(
            p.team_folders,
            vec![("W1".into(), "One".into()), ("W2".into(), "Two".into())]
        );
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::Workspaces));
    }

    /// A `/workspaces` answer that does not parse is no answer: the team
    /// folders kept, and their cached roots, stay.
    #[tokio::test]
    async fn an_unparsable_workspaces_answer_keeps_the_team_folders() {
        let (mut p, _requests, server) = listing_fixture(|id, query, _| match id {
            "TEAM" if query.contains("page") => (404, vec![], String::new()),
            "TEAM" => (200, vec![], "<html>maintenance</html>".to_string()),
            _ => (200, vec![], listing_json(&[], Some((false, None)))),
        })
        .await;
        p.team_folders = vec![("T1".into(), "Docs".into())];
        p.team_folders_source = Some(TeamFolderSource::Workspaces);
        p.folder_cache.insert("/Docs".into(), "T1".into());
        p.discover_team_folders("TEAM").await;
        server.abort();
        assert_eq!(p.team_folders, vec![("T1".into(), "Docs".into())]);
        assert_eq!(p.folder_cache.get("/Docs").map(String::as_str), Some("T1"));
        assert_eq!(p.team_folders_source, Some(TeamFolderSource::Workspaces));
    }

    /// `/docs` cached, then moved away by another client and
    /// made again under the same name. A delete of `/docs/f.txt` trashes
    /// the file at that path now, never the one in the moved folder.
    #[tokio::test]
    async fn a_folder_moved_after_caching_is_never_acted_in() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                seen.lock().unwrap().push(format!("{method} {}", uri.path()));
                async move {
                    let file = |id: &str| format!(r#"{{"data":[{{"id":"{id}","attributes":{{"name":"f.txt","type":"file"}}}}]}}"#);
                    let body = match (method.as_str(), uri.path()) {
                        ("GET", "/workdrive/api/v1/privatespace/PS/files") => {
                            r#"{"data":[{"id":"NEW","attributes":{"name":"docs","type":"folder"}}]}"#.to_string()
                        }
                        ("GET", "/workdrive/api/v1/files/NEW/files") => file("FILE9"),
                        ("GET", "/workdrive/api/v1/files/OLD/files") => file("FILE6"),
                        // Read by id, the cached folder is now under another parent.
                        ("GET", "/workdrive/api/v1/files/OLD") => folder_detail("OLD", "docs", "ARCHIVE"),
                        ("PATCH", "/workdrive/api/v1/files/FILE9") | ("PATCH", "/workdrive/api/v1/files/FILE6") => {
                            r#"{"data":{"id":"x","attributes":{"status":51}}}"#.to_string()
                        }
                        _ => return (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint".to_string()),
                    };
                    (axum::http::StatusCode::OK, body)
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        p.folder_cache.insert("/docs".into(), "OLD".into());

        let outcome = p.delete("/docs/f.txt").await;
        server.abort();
        outcome.expect("the file at the path is trashed");
        let calls = calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|c| c == "PATCH /workdrive/api/v1/files/FILE9"),
            "{calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("/OLD/") || c.contains("FILE6")),
            "the moved folder was acted in: {calls:?}"
        );
    }

    /// D1: a folder id cached before another client moved the folder away
    /// (and made a new one under its name) is not trusted by a version
    /// action: the path is walked again from the root, so the file now at
    /// the path is the one listed, and the moved folder is never asked.
    #[tokio::test]
    async fn a_version_action_walks_again_past_a_folder_moved_after_caching() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                seen.lock().unwrap().push(format!("{method} {}", uri.path()));
                async move {
                    let version = r#"{"id":"r30","attributes":{"version_number":3.0,"created_time_in_milliseconds":1794841400000,"file_size":5}}"#;
                    let file = |id: &str| format!(r#"{{"data":[{{"id":"{id}","attributes":{{"name":"f.txt","type":"file"}}}}]}}"#);
                    let body = match uri.path() {
                        "/workdrive/api/v1/privatespace/PS/files" => {
                            r#"{"data":[{"id":"NEW","attributes":{"name":"docs","type":"folder"}}]}"#.to_string()
                        }
                        "/workdrive/api/v1/files/NEW/files" => file("FILE9"),
                        "/workdrive/api/v1/files/OLD/files" => file("FILE6"),
                        "/workdrive/api/v1/files/FILE9/versions" | "/workdrive/api/v1/files/FILE6/versions" => {
                            format!(r#"{{"data":[{version}],"links":{{"cursor":{{"has_next":false}}}}}}"#)
                        }
                        _ => return (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint".to_string()),
                    };
                    (axum::http::StatusCode::OK, body)
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        p.folder_cache.insert("/docs".into(), "OLD".into());

        let versions = p.list_versions("/docs/f.txt").await;
        server.abort();
        let ids: Vec<String> = versions
            .expect("versions")
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(ids, ["FILE9:3.0"], "the file at the path now is listed");
        let calls = calls.lock().unwrap();
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("/OLD/") || c.contains("FILE6")),
            "the moved folder was asked: {calls:?}"
        );
    }

    /// The versions listing is read page by page, as a folder is: a version
    /// on the second page is listed and restored, not refused as missing.
    #[tokio::test]
    async fn a_zoho_version_on_a_later_page_is_listed_and_restored() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let restored = Arc::new(AtomicBool::new(false));
        let (seen, done) = (Arc::clone(&calls), Arc::clone(&restored));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let query = uri.query().unwrap_or_default().to_string();
                seen.lock().unwrap().push(format!("{method} {}?{query}", uri.path()));
                let done = Arc::clone(&done);
                async move {
                    let version = |id: &str, n: &str, at: u64, size: u64| {
                        format!(r#"{{"id":"{id}","attributes":{{"version_number":{n},"created_time_in_milliseconds":{at},"file_size":{size}}}}}"#)
                    };
                    let body = match uri.path() {
                        "/workdrive/api/v1/privatespace/PS/files" => {
                            r#"{"data":[{"id":"FILE9","attributes":{"name":"f.txt","type":"file"}}]}"#.to_string()
                        }
                        "/workdrive/api/v1/files/FILE9/versions" if query.contains("page%5Bnext%5D=p2") => {
                            format!(r#"{{"data":[{}],"links":{{"cursor":{{"has_next":false}}}}}}"#,
                                version("r20", "2.0", 1794841300000, 3))
                        }
                        "/workdrive/api/v1/files/FILE9/versions" => {
                            let mut rows = vec![version("r30", "3.0", 1794841400000, 5)];
                            if done.load(Ordering::SeqCst) {
                                rows.push(version("r40", "4.0", 1794841500000, 3));
                            }
                            format!(r#"{{"data":[{}],"links":{{"cursor":{{"has_next":true,"next":"https://workdrive.example/api/v1/files/FILE9/versions?page%5Bnext%5D=p2"}}}}}}"#,
                                rows.join(","))
                        }
                        "/workdrive/api/v1/versions" => {
                            done.store(true, Ordering::SeqCst);
                            // WorkDrive's documented answer names the version it made.
                            r#"{"data":{"id":"r40","type":"versions","attributes":{"version_number":4.0}}}"#.to_string()
                        }
                        _ => return (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint".to_string()),
                    };
                    (axum::http::StatusCode::OK, body)
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());

        let versions = p.list_versions("/f.txt").await.expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["FILE9:3.0", "FILE9:2.0"]);
        let outcome = p.restore_version("/f.txt", "FILE9:2.0").await;
        server.abort();
        assert!(outcome.is_ok(), "{outcome:?}");
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| c.starts_with("POST ")).count(),
            1,
            "{calls:?}"
        );
        // Every page asks for the documented page size, the first one from
        // the documented first cursor.
        let pages: Vec<&String> = calls
            .iter()
            .filter(|c| c.starts_with("GET /workdrive/api/v1/files/FILE9/versions?"))
            .collect();
        assert!(pages.len() >= 2, "{calls:?}");
        assert!(
            pages.iter().all(|c| c.contains("page%5Blimit%5D=1000")),
            "{pages:?}"
        );
        assert!(pages[0].ends_with("page%5Bnext%5D=0"), "{pages:?}");
    }

    /// A versions double that names a new page on every answer, each answer
    /// padded by `pad` bytes; gives the listing and the pages read.
    async fn zoho_endless_versions(
        pad: usize,
    ) -> (Result<Vec<super::super::FileVersion>, ProviderError>, usize) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pages = std::sync::Arc::new(AtomicUsize::new(0));
        let read = std::sync::Arc::clone(&pages);
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            let read = std::sync::Arc::clone(&read);
            async move {
            let query = uri.query().unwrap_or_default().to_string();
            if uri.path() == "/workdrive/api/v1/files/FILE9/versions" {
                read.fetch_add(1, Ordering::SeqCst);
            }
            match uri.path() {
                "/workdrive/api/v1/privatespace/PS/files" => (
                    axum::http::StatusCode::OK,
                    r#"{"data":[{"id":"FILE9","attributes":{"name":"f.txt","type":"file"}}]}"#.to_string(),
                ),
                "/workdrive/api/v1/files/FILE9/versions" => {
                    let n: u64 = query
                        .split_once("page%5Bnext%5D=p")
                        .and_then(|(_, n)| n.parse().ok())
                        .unwrap_or(0);
                    (
                        axum::http::StatusCode::OK,
                        format!(
                            r#"{{"data":[{{"id":"r{n}","attributes":{{"version_number":"{n}.0","created_time_in_milliseconds":{},"file_size":3}}}}],"links":{{"cursor":{{"has_next":true,"next":"https://workdrive.example/api/v1/files/FILE9/versions?page%5Bnext%5D=p{}"}}}},"pad":"{}"}}"#,
                            1794841300000 + n,
                            n + 1,
                            "x".repeat(pad)
                        ),
                    )
                }
                _ => (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint".to_string()),
            }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        let listed = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            p.list_versions("/f.txt"),
        )
        .await
        .expect("the listing ends");
        server.abort();
        (listed, pages.load(Ordering::SeqCst))
    }

    /// A versions listing that still names a new page at the page limit is
    /// refused, not shown cut short, and does not page on for ever.
    #[tokio::test]
    async fn a_version_listing_past_the_page_limit_is_refused() {
        let (listed, pages) = zoho_endless_versions(0).await;
        assert!(
            matches!(&listed, Err(ProviderError::TransferFailed(m)) if m.contains("did not end within")),
            "{listed:?}"
        );
        // Exactly the cap: page 200 is read, the page it names is not.
        assert_eq!(pages, super::super::VERSION_LISTING_MAX_PAGES);
    }

    /// Pages each well under the cap of one answer still add up: the
    /// listing ends on the page whose sum passes the total budget, long
    /// before the page limit. Before, only each page was bounded.
    #[tokio::test]
    async fn zoho_version_pages_end_at_the_total_byte_budget() {
        let pad = 2 * 1024 * 1024;
        let (listed, pages) = zoho_endless_versions(pad).await;
        assert!(
            matches!(&listed, Err(ProviderError::TransferFailed(m)) if m.contains("MiB")),
            "{listed:?}"
        );
        let whole_pages = super::super::VERSION_LISTING_MAX_TOTAL_BYTES / pad as u64;
        assert_eq!(pages as u64, whole_pages);
    }

    /// The id a listing gives is the one its requests carry: a `1.10` listed
    /// as a JSON number reaches the download (`?version=1.10`, that
    /// version's contents) and the restore (`revert_to` `1.10`) as written;
    /// the current version, row 0, is refused a restore.
    #[tokio::test]
    async fn a_listed_minor_version_past_the_ninth_is_the_one_downloaded_and_restored() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
                let line = format!("{method} {}{query} {body}", uri.path());
                seen.lock().unwrap().push(line.trim_end().to_string());
                async move {
                    match (uri.path(), query.as_str()) {
                        ("/workdrive/api/v1/privatespace/PS/files", _) => (
                            axum::http::StatusCode::OK,
                            r#"{"data":[{"id":"FILE9","attributes":{"name":"f.txt","type":"file"}}]}"#,
                        ),
                        ("/workdrive/api/v1/files/FILE9/versions", _) => (
                            axum::http::StatusCode::OK,
                            r#"{"data":[
                                {"id":"r9","attributes":{"version_number":1.9,"created_time_in_milliseconds":1794841300000,"file_size":4}},
                                {"id":"r10","attributes":{"version_number":1.10,"created_time_in_milliseconds":1794841200000,"file_size":3}},
                                {"id":"r20","attributes":{"version_number":2.0,"created_time_in_milliseconds":1794841400000,"file_size":5}}
                            ]}"#,
                        ),
                        ("/workdrive/api/v1/versions", _) => (axum::http::StatusCode::OK, "{}"),
                        ("/dl/v1/workdrive/download/FILE9", "?version=1.10") => {
                            (axum::http::StatusCode::OK, "ten")
                        }
                        ("/dl/v1/workdrive/download/FILE9", "?version=1.1") => {
                            (axum::http::StatusCode::OK, "one-one")
                        }
                        _ => (axum::http::StatusCode::NOT_FOUND, "unexpected endpoint"),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());

        let listed = p.list_versions("/f.txt").await.expect("versions");
        // Row 0 is 2.0, the current version: its restore is refused before
        // the revert call.
        let refused = p.restore_version("/f.txt", &listed[0].id).await;
        assert!(
            matches!(&refused, Err(ProviderError::NotSupported(m)) if m.contains("already the current")),
            "{refused:?}"
        );
        assert!(
            !calls.lock().unwrap().iter().any(|c| c.starts_with("POST ")),
            "{:?}",
            calls.lock().unwrap()
        );
        let minor = listed[1].id.clone();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        p.download_version("/f.txt", &minor, out.to_str().unwrap())
            .await
            .expect("download");
        let restored = p.restore_version("/f.txt", &minor).await;
        // The double lists the earlier current contents after the restore it
        // answered with success: the request went out, and the restore is not
        // reported done.
        assert!(
            matches!(&restored, Err(ProviderError::TransferFailed(m)) if m.contains("list its versions again")),
            "{restored:?}"
        );
        server.abort();
        assert_eq!(listed[0].id, "FILE9:2.0");
        assert_eq!(minor, "FILE9:1.10");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "ten");
        let calls = calls.lock().unwrap().clone();
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("POST /workdrive/api/v1/versions {")
                    && c.contains(r#""revert_to":"1.10""#)),
            "{calls:?}"
        );
    }

    /// The live answer of 2026-11-16, anonymised: numeric `version_number`,
    /// `file_size` and `created_time_in_milliseconds`, the current version
    /// listed among the others, no order promised.
    #[test]
    fn zoho_versions_read_the_live_fields_and_come_back_current_first() {
        let row = |id: &str, number: &str, ms: u64, size: u64| {
            format!(
                r#"{{"id":"{id}","type":"versions","attributes":{{"is_locked":false,"created_time":"nov 16, 9:08 PM","notes":"Updated through upload action","capabilities":{{"can_read":true,"can_edit":true,"can_delete":true}},"property_bits":0,"del_time":-1,"created_time_in_milliseconds":{ms},"version_number":{number},"version_id":5947404000000143015,"watermarked":0,"is_minor_version":false,"created_by":"Test User","file_size":{size},"is_hidden_version":false,"size_in_bytes":0}}}}"#
            )
        };
        let body = format!(
            r#"{{"data":[{},{},{}]}}"#,
            row("res-2", "2.0", 1_794_859_702_423, 11),
            row("res-3", "3.0", 1_794_859_732_000, 16),
            row("res-1", "1.0", 1_794_859_672_000, 7),
        );
        let parsed: super::JsonApiListResponse<super::VersionResource> =
            serde_json::from_str(&body).expect("the live answer parses");
        let versions = super::versions_in_dialog_order("F1", parsed.data).expect("numbered");
        let rows: Vec<(&str, u64)> = versions.iter().map(|v| (v.id.as_str(), v.size)).collect();
        // The id is the version number, bound to the file it was listed from.
        assert_eq!(rows, [("F1:3.0", 16), ("F1:2.0", 11), ("F1:1.0", 7)]);
        assert_eq!(
            versions[1].modified.as_deref(),
            Some("2026-11-16 20:08:22Z")
        );
        assert_eq!(versions[0].modified_by.as_deref(), Some("Test User"));
    }

    /// An older answer: the number and the size as strings, the size only
    /// under the documented `size_in_bytes`; the current one is the highest
    /// number even when another row carries a later time.
    #[test]
    fn zoho_versions_read_string_numbers_and_size_in_bytes() {
        let parsed: super::JsonApiListResponse<super::VersionResource> = serde_json::from_str(
            r#"{"data":[
                {"id":"r2","attributes":{"version_number":"2.0","created_time_in_milliseconds":1794841300000,"size_in_bytes":"11"}},
                {"id":"r3","attributes":{"version_number":"3.0","created_time_in_milliseconds":1794841250000,"size_in_bytes":"16"}},
                {"id":"r1","attributes":{"version_number":1,"created_time_in_milliseconds":"1794841200000","file_size":7}}
            ]}"#,
        )
        .expect("string numbers parse");
        let versions = super::versions_in_dialog_order("F1", parsed.data).expect("numbered");
        let rows: Vec<(&str, u64)> = versions.iter().map(|v| (v.id.as_str(), v.size)).collect();
        assert_eq!(rows, [("F1:3.0", 16), ("F1:2.0", 11), ("F1:1.0", 7)]);
        assert!(versions
            .iter()
            .all(|v| v.modified.is_some() && v.modified_by.is_none()));
    }

    /// Minor versions past the ninth: `1.10` is newer than `1.9` and keeps
    /// its own number as its id (a float would read it `1.1`), written as a
    /// JSON number as the live answer does, and as a string.
    #[test]
    fn zoho_minor_versions_past_the_ninth_keep_their_number_and_place() {
        for (ten, nine) in [("1.10", "1.9"), (r#""1.10""#, r#""1.9""#)] {
            let body = format!(
                r#"{{"data":[
                    {{"id":"r9","attributes":{{"version_number":{nine},"created_time_in_milliseconds":1794841300000,"file_size":9}}}},
                    {{"id":"r10","attributes":{{"version_number":{ten},"created_time_in_milliseconds":1794841200000,"file_size":10}}}},
                    {{"id":"r2","attributes":{{"version_number":1.2,"created_time_in_milliseconds":1794841100000,"file_size":2}}}}
                ]}}"#
            );
            let parsed: super::JsonApiListResponse<super::VersionResource> =
                serde_json::from_str(&body).expect("versions parse");
            let versions = super::versions_in_dialog_order("F1", parsed.data).expect("numbered");
            let rows: Vec<(&str, u64)> = versions.iter().map(|v| (v.id.as_str(), v.size)).collect();
            assert_eq!(
                rows,
                [("F1:1.10", 10), ("F1:1.9", 9), ("F1:1.2", 2)],
                "{ten}"
            );
        }
    }

    /// The fallback `size_in_bytes` carries its unit in Zoho's sample
    /// (`"90.0 KB"`): read with it, a numeric string as bytes; `file_size`
    /// stays authoritative when present. A row without a version number has
    /// nothing a download or a restore takes: the listing is refused.
    #[test]
    fn zoho_version_sizes_read_their_unit_and_a_row_without_a_number_is_refused() {
        let parsed: super::JsonApiListResponse<super::VersionResource> = serde_json::from_str(
            r#"{"data":[
                {"id":"r2","attributes":{"version_number":"2.0","size_in_bytes":"90.0 KB"}},
                {"id":"r1","attributes":{"version_number":"1.0","size_in_bytes":"11"}},
                {"id":"r3","attributes":{"version_number":"3.0","file_size":5,"size_in_bytes":"90.0 KB"}}
            ]}"#,
        )
        .unwrap();
        let versions = super::versions_in_dialog_order("F1", parsed.data).expect("numbered");
        let sizes: Vec<u64> = versions.iter().map(|v| v.size).collect();
        assert_eq!(sizes, [5, 92_160, 11]);
        let parsed: super::JsonApiListResponse<super::VersionResource> = serde_json::from_str(
            r#"{"data":[
                {"id":"r2","attributes":{"version_number":"2.0","file_size":3}},
                {"id":"r1","attributes":{"file_size":2}}
            ]}"#,
        )
        .unwrap();
        let refused = super::versions_in_dialog_order("F1", parsed.data);
        assert!(
            matches!(&refused, Err(ProviderError::ParseError(m)) if m.contains("without its version number")),
            "{refused:?}"
        );
    }

    /// A version is listed bound to its file: once another file holds the
    /// path (a replacement that also has a `2.0`), a download or a restore
    /// of the listed `2.0` is refused before any request reaches the new
    /// file, and an id that was never listed bound is refused too.
    #[tokio::test]
    async fn a_zoho_version_of_a_replaced_file_is_refused() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                seen.lock().unwrap().push(format!("{method} {}", uri.path()));
                async move {
                    match uri.path() {
                        // The path now holds NEWFILE, listed earlier as FILE9.
                        "/workdrive/api/v1/privatespace/PS/files" => (
                            axum::http::StatusCode::OK,
                            r#"{"data":[{"id":"NEWFILE","attributes":{"name":"f.txt","type":"file"}}]}"#,
                        ),
                        "/workdrive/api/v1/files/NEWFILE/versions" => (
                            axum::http::StatusCode::OK,
                            r#"{"data":[
                                {"id":"n20","attributes":{"version_number":2.0,"file_size":3}},
                                {"id":"n30","attributes":{"version_number":3.0,"file_size":5}}
                            ]}"#,
                        ),
                        _ => (axum::http::StatusCode::OK, "{}"),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = ZohoWorkdriveProvider::new(config("com"));
        p.endpoint_override = Some(format!("http://{addr}"));
        p.test_access_token = Some("test-token".into());
        p.connected = true;
        p.privatespace_id = Some("PS".into());
        p.current_folder_id = "PS".into();
        p.folder_cache.insert("/".into(), "PS".into());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        let out = out.to_str().unwrap();
        for id in ["FILE9:2.0", "2.0"] {
            assert!(p.download_version("/f.txt", id, out).await.is_err(), "{id}");
            assert!(p.restore_version("/f.txt", id).await.is_err(), "{id}");
        }
        server.abort();
        let calls = calls.lock().unwrap().clone();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("POST ") || c.contains("/download/")),
            "{calls:?}"
        );
        assert!(!std::path::Path::new(out).exists());
    }

    /// The documented restore body: `revert_to` carries the version number.
    #[test]
    fn a_zoho_restore_names_the_version_number_and_the_file() {
        let body: serde_json::Value =
            serde_json::from_str(&super::restore_version_body("file-1", "2.0")).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"data":{"attributes":{"revert_to":"2.0","resource_id":"file-1"},"type":"versions"}})
        );
    }

    /// The rclone export's Zoho discovery stays bound to the account the
    /// profile list was read under: the fixture moves the active account to
    /// B inside `discover_team`, and the recorded binding must still be A.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn rclone_root_folder_discovery_keeps_the_captured_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::zoho_workdrive::tests::rclone_root_folder_discovery_keeps_the_captured_account",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        crate::credential_store::CredentialStore::clear_cache();
        crate::credential_store::CredentialStore::bootstrap_master_password("zoho-discovery-bind")
            .unwrap();
        crate::credential_store::CredentialStore::unlock_with_master("zoho-discovery-bind", None)
            .unwrap();
        let store = crate::credential_store::CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let captured =
            crate::user_partitions::cli_create_user(&store, "Zoho captured", None, None, None)
                .unwrap();
        let active =
            crate::user_partitions::cli_create_user(&store, "Zoho active", None, None, None)
                .unwrap();
        crate::user_partitions::cli_set_active_user(&store, active.id).unwrap();

        let fixture = arm_discovery_test_fixture(active.id);
        let _ = ZohoWorkdriveProvider::rclone_root_folder_id_for_export(
            "zoho-profile",
            "cid",
            "csecret",
            "us",
            Some(captured.id),
        )
        .await;
        assert_eq!(discovery_test_log(), vec![captured.id]);
        drop(fixture);
        assert!(discovery_test_fixture().is_none());

        crate::credential_store::CredentialStore::clear_cache();
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }

    /// A request error's text names its URL, and a WorkDrive URL carries
    /// the server's own ids and page cursors: every request error here
    /// drops it, a folder or version page included. `body_broke_off` takes
    /// the error itself and drops its URL there.
    #[test]
    fn no_request_error_shows_its_url() {
        let source = include_str!("zoho_workdrive.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        for (line, text) in production.lines().enumerate() {
            let shows_url = text.contains("map_http_err(|e|")
                && (text.contains("e.to_string()")
                    || text.contains("{e}")
                    || (text.contains("\", e)") && !text.contains("body_broke_off(")));
            assert!(
                !shows_url,
                "zoho_workdrive.rs:{}: {}",
                line + 1,
                text.trim()
            );
        }
    }

    /// WorkDrive asks for a minute's wait after a 429: a Stop ends it, and the
    /// upload is not sent again.
    #[tokio::test]
    async fn a_stop_during_a_refused_upload_does_not_wait_the_minute() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|_, _| fixture::reply(429, "")).await;
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.test_access_token = Some("test-token".into());
        seen.stop_on(Some("POST"));
        let client = reqwest::Client::new();
        let retry = HttpRetryConfig::default();
        let upload = provider.send_paced_upload(
            |auth| std::future::ready(Ok(client.post(&base).header(AUTHORIZATION, auth))),
            &retry,
        );
        let started = std::time::Instant::now();
        let outcome = stoppable(seen.as_ref(), upload).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.count("POST"), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    /// A Stop pressed while the copy still looks things up sends no write;
    /// without one the same copy is sent.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, _| {
            if request.starts_with("POST") {
                fixture::reply(
                    200,
                    r#"{"data":[{"id":"C","attributes":{"name":"a.txt"},"type":"files"}]}"#,
                )
            } else {
                fixture::reply(
                    200,
                    r#"{"data":[{"id":"F","attributes":{"name":"a.txt","type":"file"}}]}"#,
                )
            }
        })
        .await;
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(base);
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.privatespace_id = Some("ROOT".into());
        provider
            .folder_cache
            .insert("/".to_string(), "ROOT".to_string());
        provider.current_folder_id = "ROOT".to_string();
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

    /// Once the copy is made it gets its name, Stop or not, also when the
    /// rename fails at first.
    #[tokio::test]
    async fn a_stop_after_the_copy_still_names_it() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, nth| {
            if request.starts_with("POST") {
                fixture::reply(
                    200,
                    r#"{"data":[{"id":"C","attributes":{"name":"a.txt"},"type":"files"}]}"#,
                )
            } else if request.starts_with("PATCH") {
                fixture::reply(if nth == 1 { 503 } else { 200 }, "{}")
            } else {
                fixture::reply(
                    200,
                    r#"{"data":[{"id":"F","attributes":{"name":"a.txt","type":"file"}}]}"#,
                )
            }
        })
        .await;
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(base);
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.privatespace_id = Some("ROOT".into());
        provider
            .folder_cache
            .insert("/".to_string(), "ROOT".to_string());
        provider.current_folder_id = "ROOT".to_string();
        provider.retry.base_delay_ms = 1;
        seen.stop_on(Some("POST"));
        let copy = provider.server_side_copy("/a.txt", "/b.txt");
        stoppable(seen.as_ref(), copy).await.expect("a whole copy");
        assert_eq!(seen.count("PATCH"), 2);
    }

    /// The account's limit makes WorkDrive wait a minute before a lookup is
    /// sent again: a Stop ends that wait.
    #[tokio::test]
    async fn a_stop_ends_the_wait_of_a_refused_lookup() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|_, _| fixture::reply(429, "")).await;
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(base);
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.privatespace_id = Some("ROOT".into());
        provider
            .folder_cache
            .insert("/".to_string(), "ROOT".to_string());
        provider.current_folder_id = "ROOT".to_string();
        seen.stop_on(Some("GET"));
        let started = std::time::Instant::now();
        let copy = provider.server_side_copy("/a.txt", "/b.txt");
        let outcome = stoppable(seen.as_ref(), copy).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(seen.count("GET"), 1);
    }

    /// A Stop ends the wait for a folder's turn to be listed.
    #[tokio::test]
    async fn a_stop_ends_the_wait_for_a_listing_turn() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|_, _| fixture::reply(200, r#"{"data":[]}"#)).await;
        let mut provider = ZohoWorkdriveProvider::new(config("com"));
        provider.endpoint_override = Some(base);
        provider.test_access_token = Some("test-token".into());
        provider.connected = true;
        provider.privatespace_id = Some("ROOT".into());
        provider
            .folder_cache
            .insert("/".to_string(), "ROOT".to_string());
        provider.current_folder_id = "ROOT".to_string();
        let pace = ZohoPace {
            calls: super::super::tpslimit::TpsLimiter::new(100.0, 1.0),
            listings: FolderListings::new(1, std::time::Duration::from_secs(30)),
        };
        let taken = pace.listings.reserve("ROOT", tokio::time::Instant::now());
        assert!(taken.is_none());
        provider.pace = std::sync::Arc::new(pace);
        seen.press_stop();
        let started = std::time::Instant::now();
        let copy = provider.server_side_copy("/a.txt", "/b.txt");
        let outcome = stoppable(seen.as_ref(), copy).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(seen.count("GET"), 0);
    }
}
