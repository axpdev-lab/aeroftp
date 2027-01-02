//! Azure Blob Storage Provider
//!
//! Implements StorageProvider for Azure Blob Storage using the REST API.
//! Supports Shared Key and SAS token authentication.
//!
//! ## Limitations (documented)
//! - AZ-008: No lease management (complex, rarely needed for file manager)
//! - AZ-009: No snapshot support
//! - AZ-010: Only block blob type supported (append/page blobs not used in file manager)
//! - AZ-011: No storage quota API (Azure Blob has no native quota endpoint)

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use quick_xml::events::Event;
use quick_xml::Reader;
use reqwest::header::{
    HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE, IF_MATCH, IF_NONE_MATCH, RANGE,
};
use secrecy::ExposeSecret;
use sha2::Sha256;
use tokio::io::AsyncReadExt;
use tracing::{debug, info, warn};

use super::types::AzureConfig;
use super::{
    sanitize_api_error, HttpRetryConfig, MultipartHandle, ProviderError,
    ProviderTransferExecutorKind, ProviderType, RemoteEntry, ShareLinkCapabilities,
    ShareLinkOptions, ShareLinkResult, StorageProvider, UploadedPart,
};

type HmacSha256 = Hmac<Sha256>;

/// Azure API version
const API_VERSION: &str = "2024-11-04";

/// Blob access tiers `Set Blob Tier` accepts (Archive rehydrates through the same call).
pub const AZURE_ACCESS_TIERS: &[&str] = &["Hot", "Cool", "Cold", "Archive"];

/// AZ-001: Threshold for switching from single Put Blob to block upload (100 MB)
const BLOCK_UPLOAD_THRESHOLD: u64 = 100 * 1024 * 1024;

/// AZ-001: Block size for Put Block requests (4 MB)
const BLOCK_SIZE: usize = 4 * 1024 * 1024;

/// DAG multipart uses a larger chunk than the legacy sequential helper so the
/// graph has enough fan-out without creating excessive Azure Put Block calls.
const DAG_MULTIPART_BLOCK_SIZE: u64 = 8 * 1024 * 1024;
const DAG_MULTIPART_MAX_PARALLEL: u8 = 4;
/// Size at or above which the shaped graph fans out into parallel Put Block
/// uploads. Below it a single-shot upload is faster: the 2026-05-29 lab
/// benchmark measured the parallel fan-out losing 17% at 100 MiB but winning
/// 69% at 256 MiB, so the crossover is kept conservatively at 200 MiB (audit
/// Patch Set 2). Distinct from the legacy `BLOCK_UPLOAD_THRESHOLD`.
const DAG_MULTIPART_THRESHOLD: u64 = 200 * 1024 * 1024;

/// AZ-016: Maximum time to wait for async copy completion (5 minutes)
const COPY_POLL_TIMEOUT_SECS: u64 = 300;

/// AZ-016: Interval between copy status polls (2 seconds)
const COPY_POLL_INTERVAL_MS: u64 = 2000;

/// AZ-005: Default retry configuration for Azure requests
fn azure_retry_config() -> HttpRetryConfig {
    HttpRetryConfig::default()
}

/// Parse Azure XML error response into a clean "Code: Message" string.
/// Falls back to sanitize_api_error if XML parsing fails.
fn parse_azure_xml_error(body: &str) -> String {
    let mut reader = Reader::from_str(body);
    // No trim_text: fragments around XML entities must survive intact;
    // code/message are trimmed once at output below.
    reader.config_mut().trim_text(false);
    let mut code = String::new();
    let mut message = String::new();
    let mut current_tag = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                current_tag = e.name().as_ref().to_string();
            }
            Ok(Event::Text(ref e)) => {
                let text = e.as_ref().to_string();
                if text.trim().is_empty() {
                    continue;
                }
                match current_tag.as_str() {
                    "Code" => code.push_str(&text),
                    "Message" if message.lines().count() <= 1 => {
                        // Azure messages often end with technical details after \n;
                        // keep only the first line of the FIRST text fragment.
                        message.push_str(text.lines().next().unwrap_or(&text));
                    }
                    _ => {}
                }
            }
            Ok(Event::GeneralRef(ref e)) => {
                if let Some(ch) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                    match current_tag.as_str() {
                        "Code" => code.push_str(&ch),
                        "Message" if message.lines().count() <= 1 => message.push_str(&ch),
                        _ => {}
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    let code = code.trim().to_string();
    let message = message.trim().to_string();
    if !code.is_empty() {
        if message.is_empty() {
            code
        } else {
            format!("{}: {}", code, message)
        }
    } else {
        sanitize_api_error(body)
    }
}

/// KE-E2: Azure Blob rate-limit detection.
///
/// Azure Storage signals throttling primarily through **503 ServerBusy**
/// (`<Code>ServerBusy</Code>` in the XML body), occasionally accompanied
/// by **429 TooManyRequests** on the newer DFS / hot-path endpoints. The
/// `Retry-After` header is always present on a real throttle response
/// (Azure spec). Other 503 reasons (`InternalError`, `OperationTimedOut`)
/// are surfaced as retryable transients by `send_with_retry` but are NOT
/// rate-limit signals; only the explicit `ServerBusy` body counts.
fn azure_is_rate_limited(status: u16, body: &str) -> bool {
    if status == 429 {
        return true;
    }
    if status == 503 {
        return body.contains("<Code>ServerBusy</Code>");
    }
    false
}

/// KE-E2: Compute the marker tail to append to an Azure `ProviderError`
/// when the response was rate-limited and a usable `Retry-After` header
/// was present. Returns `None` when not a throttle signal or the hint is
/// missing/unparseable. Pure-fn for test coverage.
fn azure_retry_marker_tail(status: u16, body: &str, retry_header: Option<&str>) -> Option<String> {
    if !azure_is_rate_limited(status, body) {
        return None;
    }
    let hint = super::retry_after::parse_retry_after_seconds(retry_header.unwrap_or(""))?;
    Some(crate::transfer_dag::adaptive::embed_retry_after_marker(
        hint.as_secs(),
    ))
}

/// KE-E2: Build the error message tail for an Azure HTTP failure,
/// appending the Retry-After marker if the response is a throttle
/// signal. Use this at every error site that returns
/// `ProviderError::TransferFailed(...)` or `Other(...)` from an Azure
/// HTTP response.
fn format_azure_error(
    prefix: &str,
    status: reqwest::StatusCode,
    body: &str,
    retry_header: Option<&str>,
) -> String {
    let mut msg = format!("{}: {} ({})", prefix, parse_azure_xml_error(body), status);
    if let Some(tail) = azure_retry_marker_tail(status.as_u16(), body, retry_header) {
        msg.push_str(&tail);
    }
    msg
}

/// Azure list blobs XML item
#[derive(Debug)]
struct BlobItem {
    name: String,
    size: u64,
    last_modified: Option<String>,
    /// Directory entry: a `BlobPrefix`, an HNS blob whose `ResourceType` is
    /// `directory`, or a flat `hdi_isfolder=true` stub. A zero-byte file is
    /// not a directory.
    is_prefix: bool,
}

/// Azure Blob Storage Provider
pub struct AzureProvider {
    /// What the last `download` read, see `DownloadTime`.
    download_time: super::multi_thread::DownloadTime,
    config: AzureConfig,
    client: reqwest::Client,
    connected: bool,
    current_prefix: String,
    /// KE-B4.1: Override for the number of `Put Block` requests in flight
    /// during `upload_blocks`. `None` keeps the historical sequential
    /// behaviour (one block at a time). Range `[1, MAX]` enforced by the
    /// setter; `0` resets to default.
    upload_concurrency_override: Option<usize>,
    /// KE-B4.2: Reserved for future Content-MD5 metadata gating. AeroFTP
    /// does not currently send `x-ms-blob-content-md5` on uploads, so this
    /// flag is structurally wired but has no observable effect today. It
    /// will gate the future MD5-on-upload code path once that lands.
    disable_checksum: bool,
    /// KE-B4.3: Apply this access tier to every successful upload as a
    /// post-PUT `Set Blob Tier` call. Values: `Hot`, `Cool`, `Cold`,
    /// `Archive`. Vendor-specific tiers are passed through; Azure rejects
    /// unknown values at the API level.
    access_tier_override: Option<String>,
    /// KE-B4.4: When true, every upload first issues a HEAD on the target
    /// blob; if the response indicates the existing blob is in Archive
    /// tier, the blob is DELETEd before the new PUT. Without this flag,
    /// overwriting an Archive blob fails with `BlobArchived`.
    archive_tier_delete: bool,
}

impl Clone for AzureProvider {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            client: self.client.clone(),
            connected: self.connected,
            current_prefix: self.current_prefix.clone(),
            download_time: Default::default(),
            upload_concurrency_override: self.upload_concurrency_override,
            disable_checksum: self.disable_checksum,
            access_tier_override: self.access_tier_override.clone(),
            archive_tier_delete: self.archive_tier_delete,
        }
    }
}

/// A folder copy that failed at `name` after `copied` of its `total`
/// objects (folder markers included). A first write (always a marker) that
/// was refused for certain wrote nothing, and ends the copy as
/// [`ProviderError::CopyRefused`]: the other way, file by file, writes
/// without the condition and could overwrite another writer's blob.
/// Any other failure left the destination changed, or may have: a partial
/// copy, never retried another way, whose message never asks to remove the destination
/// wholesale, which can hold objects another writer put there.
fn partial_blob_copy(
    copied: usize,
    total: usize,
    source: &str,
    target: &str,
    name: &str,
    error: ProviderError,
) -> ProviderError {
    if copied == 0 {
        match error {
            ProviderError::AlreadyExists(_) => return error,
            ProviderError::ServerError(why) => {
                return ProviderError::CopyRefused(format!(
                    "Nothing was copied, {source} is unchanged: the service refused the first write of the folder copy, which is sent so that it never overwrites anything at {target} ({why}). If the service does not support such writes, download the folder and upload it again instead"
                ))
            }
            _ => {}
        }
    }
    ProviderError::PartialCopy(format!(
        "Copied {copied} of {total} objects of {source} to {target} (folder markers included), then {name} failed: {error}. {source} is unchanged; {target} holds the objects copied so far and possibly objects written there by others, so check it before removing anything or copying again"
    ))
}

/// The error of a folder copy that failed before its first write. One whose
/// text would send the folder file by file, with writes that can overwrite,
/// is a [`ProviderError::CopyRefused`] instead.
fn folder_read_error(source: &str, error: ProviderError) -> ProviderError {
    if crate::copy_fallback::should_attempt_copy_fallback(&error) {
        return ProviderError::CopyRefused(format!(
            "Nothing was copied, {source} is unchanged: the source or the destination could not be read ({error})"
        ));
    }
    error
}

/// The error of a failed write of a folder copy, sent with `If-None-Match:
/// *`. Only the codes of that condition say that someone else wrote `path`:
/// 409 and 412 also answer an archived source, a lease or a pending copy.
/// A status that does not prove the write was refused is a partial copy.
fn conditional_write_error(
    what: &str,
    path: &str,
    status: u16,
    code: Option<&str>,
    body: &str,
) -> ProviderError {
    if let Some("BlobAlreadyExists" | "ConditionNotMet" | "TargetConditionNotMet") = code {
        return ProviderError::AlreadyExists(format!(
            "{path} appeared at the destination while copying, written by someone else, and was left untouched"
        ));
    }
    let message = format!(
        "{what} failed (HTTP {status} {}): {}",
        shown_error_code(code),
        sanitize_api_error(body)
    );
    if super::server_copy_progress::write_was_refused(status) {
        ProviderError::ServerError(message)
    } else {
        ProviderError::PartialCopy(message)
    }
}

/// The error codes of Put Blob and Copy Blob that a message names. The header
/// is the endpoint's own text, which can echo a part of the signed request.
const SHOWN_ERROR_CODES: &[&str] = &[
    "AccountBeingCreated",
    "AccountIsDisabled",
    "AuthenticationFailed",
    "AuthorizationFailure",
    "AuthorizationPermissionMismatch",
    "BlobArchived",
    "BlobBeingRehydrated",
    "BlobImmutableDueToLegalHold",
    "BlobImmutableDueToPolicy",
    "BlobNotFound",
    "BlobOperationNotSupported",
    "CannotVerifyCopySource",
    "ConditionHeadersNotSupported",
    "ContainerBeingDeleted",
    "ContainerDisabled",
    "ContainerNotFound",
    "CopyAcrossAccountsNotSupported",
    "FeatureVersionMismatch",
    "InsufficientAccountPermissions",
    "InternalError",
    "InvalidAuthenticationInfo",
    "InvalidBlobType",
    "InvalidHeaderValue",
    "InvalidInput",
    "InvalidQueryParameterValue",
    "InvalidResourceName",
    "InvalidSourceBlobType",
    "InvalidUri",
    "KeyVaultAccessTokenCannotBeAcquired",
    "KeyVaultEncryptionKeyNotFound",
    "KeyVaultVaultNotFound",
    "LeaseIdMismatchWithBlobOperation",
    "LeaseIdMissing",
    "LeaseLost",
    "LeaseNotPresentWithBlobOperation",
    "MissingContentLengthHeader",
    "MissingRequiredHeader",
    "MultipleConditionHeadersNotSupported",
    "NoAuthenticationInformation",
    "NotImplemented",
    "OperationTimedOut",
    "PendingCopyOperation",
    "RequestBodyTooLarge",
    "ResourceNotFound",
    "ServerBusy",
    "SnapshotsPresent",
    "SourceConditionNotMet",
    "SystemInUse",
    "UnauthorizedBlobOverwrite",
    "UnsupportedHeader",
    "UnsupportedHttpVerb",
];

/// `code` as a message may show it: a known code, or fixed text.
fn shown_error_code(code: Option<&str>) -> &'static str {
    let Some(code) = code else {
        return "without an error code";
    };
    SHOWN_ERROR_CODES
        .iter()
        .find(|known| **known == code)
        .copied()
        .unwrap_or("with an unrecognized error code")
}

/// Tells a page of a blob listing that is whole from one that is cut off or
/// not well-formed, which would read as a page with fewer blobs.
#[derive(Default)]
struct ListingCompleteness {
    /// The reader ends quietly inside an open element, so they are counted.
    open_elements: usize,
    any_element: bool,
    has_blobs: bool,
}

impl ListingCompleteness {
    fn see(&mut self, event: &Result<Event<'_>, quick_xml::Error>) -> Result<(), ProviderError> {
        if let Ok(Event::Start(e) | Event::Empty(e)) = event {
            self.has_blobs |= self.open_elements == 1 && e.name().as_ref() == "Blobs";
        }
        match event {
            Ok(Event::Start(e) | Event::Empty(e))
                if self.open_elements == 0
                    && (self.any_element || e.name().as_ref() != "EnumerationResults") =>
            {
                return Err(ProviderError::ParseError(
                    "The server did not return a blob listing".to_string(),
                ));
            }
            Ok(Event::Start(_)) => {
                self.open_elements += 1;
                self.any_element = true;
            }
            Ok(Event::Empty(_)) => self.any_element = true,
            Ok(Event::End(_)) => self.open_elements = self.open_elements.saturating_sub(1),
            Ok(Event::Eof) if !self.has_blobs || self.open_elements > 0 => {
                return Err(ProviderError::ParseError(
                    "The server's list of blobs ends before it is complete".to_string(),
                ));
            }
            // The reader's own text quotes the page, which can repeat the
            // session signature it was asked with.
            Err(_) => {
                return Err(ProviderError::ParseError(
                    "The server's list of blobs cannot be read: it is not valid XML".to_string(),
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

/// The `x-ms-error-code` of a failed answer.
fn error_code_of(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get("x-ms-error-code")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// The `x-ms-copy-id` a Copy Blob answer or a blob HEAD names.
fn copy_id_of(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get("x-ms-copy-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// What the answer to an accepted Copy Blob says of the copy.
enum CopyAnswer {
    Done,
    Pending {
        copy_id: String,
    },
    /// Nothing in the answer says the copy was made, or it says it was not.
    Unconfirmed(String),
}

/// Reads the success answer of a Copy Blob. Only `success` confirms a copy: a
/// 202 is an acceptance, so one whose status is missing, unreadable or unknown
/// confirms nothing. An answer other than 202 that names no status at all is a
/// finished request.
fn copy_answer(resp: &reqwest::Response) -> CopyAnswer {
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_ascii_lowercase())
    };
    match header("x-ms-copy-status").as_deref() {
        Some("success") => CopyAnswer::Done,
        Some("pending") => match copy_id_of(resp) {
            Some(copy_id) => CopyAnswer::Pending { copy_id },
            // A pending copy is confirmed only by its own id: an answer
            // without one leaves nothing to tell this copy from another write.
            None => CopyAnswer::Unconfirmed(
                "The copy could not be confirmed: the service accepted it as pending without naming its copy id".to_string(),
            ),
        },
        Some("failed") => {
            let reason = resp
                .headers()
                .get("x-ms-copy-status-description")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("unknown reason");
            CopyAnswer::Unconfirmed(format!("Copy failed: {reason}"))
        }
        Some("aborted") => CopyAnswer::Unconfirmed("The copy was aborted".to_string()),
        None if resp.status() != reqwest::StatusCode::ACCEPTED
            && !resp.headers().contains_key("x-ms-copy-status") =>
        {
            CopyAnswer::Done
        }
        _ => CopyAnswer::Unconfirmed(
            "The copy could not be confirmed: the service accepted it without a copy status this client knows".to_string(),
        ),
    }
}

/// `ResourceType` wins, then `hdi_isfolder=true`. Same order as `stat`.
/// An empty element is absent. Size is not consulted.
fn blob_lists_as_directory(resource_type: Option<&str>, hdi_isfolder: Option<bool>) -> bool {
    match resource_type.map(str::trim).filter(|kind| !kind.is_empty()) {
        Some(kind) => kind.eq_ignore_ascii_case("directory"),
        None => hdi_isfolder == Some(true),
    }
}

/// One child of the listed prefix.
///
/// `directory_prefix` trims the delimiter off a `BlobPrefix` name. A blob
/// keeps a trailing slash, so the `<path>/` marker `mkdir` writes still fails
/// the depth filter and does not show up as a file. A name that does not
/// start with the requested prefix is dropped: a hierarchical-namespace
/// account returns the directory `photos` while listing `photos/`.
fn listing_child_name(raw: &str, strip_prefix: &str, directory_prefix: bool) -> Option<String> {
    if !strip_prefix.is_empty() && !raw.starts_with(strip_prefix) {
        return None;
    }
    let rest = raw.strip_prefix(strip_prefix).unwrap_or(raw);
    let rest = if directory_prefix {
        rest.trim_end_matches('/')
    } else {
        rest
    };
    let rest = rest.trim_start_matches('/');
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest.to_string())
}

/// Keep one directory when a blob and a `BlobPrefix` name the same path.
/// A file that shares the display name is a different entry.
///
/// `directories` maps a directory name to its index. Only directories are
/// indexed, so a file of the same name stays a second entry. The map lives
/// for the whole enumeration, including across pages.
fn push_listing_item(
    items: &mut Vec<BlobItem>,
    directories: &mut HashMap<String, usize>,
    item: BlobItem,
) {
    if item.is_prefix {
        if let Some(&index) = directories.get(&item.name) {
            let existing = &mut items[index];
            if existing.last_modified.is_none() {
                existing.last_modified = item.last_modified;
            }
            if existing.size == 0 {
                existing.size = item.size;
            }
            return;
        }
        directories.insert(item.name.clone(), items.len());
    }
    items.push(item);
}

impl AzureProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: AzureConfig) -> Self {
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
            connected: false,
            current_prefix: String::new(),
            download_time: Default::default(),
            upload_concurrency_override: None,
            disable_checksum: false,
            access_tier_override: None,
            archive_tier_delete: false,
        }
    }

    /// Default parallelism for block uploads. `1` keeps the historical
    /// sequential ordering used by `upload_blocks`. Overridable through
    /// `set_upload_concurrency`.
    pub const UPLOAD_CONCURRENCY_DEFAULT: usize = 1;
    /// Ceiling enforced by `set_upload_concurrency`. Azure tolerates more
    /// than this but it rarely improves throughput once the link is full.
    pub const UPLOAD_CONCURRENCY_MAX: usize = 32;

    /// KE-B4.1: Override the number of `Put Block` requests in flight
    /// during `upload_blocks`. Clamped to `[1, UPLOAD_CONCURRENCY_MAX]`.
    /// `0` resets to default.
    pub fn set_upload_concurrency(&mut self, parts_in_flight: usize) {
        if parts_in_flight == 0 {
            self.upload_concurrency_override = None;
            return;
        }
        self.upload_concurrency_override =
            Some(parts_in_flight.clamp(1, Self::UPLOAD_CONCURRENCY_MAX));
    }

    /// Effective block-upload concurrency, honoring any override.
    pub fn effective_upload_concurrency(&self) -> usize {
        self.upload_concurrency_override
            .unwrap_or(Self::UPLOAD_CONCURRENCY_DEFAULT)
    }

    /// KE-B4.2: Toggle the (currently structural) `disable_checksum` flag.
    /// No-op on the wire today; reserved for the future MD5-on-upload path.
    pub fn set_disable_checksum(&mut self, enabled: bool) {
        self.disable_checksum = enabled;
    }

    /// KE-B4.3: Set the access tier applied to every successful upload as
    /// a post-PUT `Set Blob Tier` call. Whitespace-only normalises to None.
    pub fn set_access_tier(&mut self, tier: Option<String>) {
        self.access_tier_override = tier.filter(|s| !s.trim().is_empty());
    }

    /// KE-B4.4: Toggle the pre-upload Archive-tier delete pattern.
    pub fn set_archive_tier_delete(&mut self, enabled: bool) {
        self.archive_tier_delete = enabled;
    }

    /// Effective access tier: runtime override or None (no tier change).
    fn effective_access_tier(&self) -> Option<&str> {
        self.access_tier_override.as_deref()
    }

    fn dag_block_id(part_number: u32) -> Result<String, ProviderError> {
        if part_number == 0 {
            return Err(ProviderError::InvalidConfig(
                "Azure multipart part numbers are 1-based".to_string(),
            ));
        }

        // Azure requires every block ID for a blob to have the same length
        // before Base64 encoding. Twenty digits leaves ample room while
        // keeping the final encoded token compact and XML-safe.
        let raw = format!("{:020}", part_number);
        Ok(BASE64.encode(raw.as_bytes()))
    }

    /// The two blobs a directory can be made of, once nothing else is under
    /// it: the `<path>/` marker `mkdir` writes and the `hdi_isfolder` stub.
    async fn delete_directory_markers(&mut self, path: &str) -> Result<(), ProviderError> {
        // `mkdir` writes a zero-byte marker blob named `<path>/` so an empty
        // folder survives a listing. That marker is invisible to `list`: with
        // prefix `<path>/` it comes back as a blob whose name IS the prefix, so
        // stripping the prefix leaves an empty string and the entry is dropped.
        // The loop above therefore never deleted it, and `rmdir` reported
        // "Removed empty directory" while the folder was still there on the
        // next listing. Delete it explicitly; a folder that only ever held
        // files has no marker, so a 404 here is the normal case and must not
        // fail the operation.
        let blob_path = self
            .resolve_blob_path(path)
            .trim_end_matches('/')
            .to_string();
        self.delete_directory_blob(&format!("{blob_path}/"), "directory marker", None)
            .await?;

        // The directory can also be a blob named `<path>` that carries
        // `hdi_isfolder=true`: the directory of a hierarchical-namespace
        // account, or the stub AzCopy (`--include-directory-stub`) and ADLS
        // migrations leave on a flat account. `stat` reports it as a
        // directory, so `rm` comes here, and deleting only the marker
        // answered Ok while the stub stayed. A blob without the flag is a
        // file that only shares the folder's name, and it stays. The blob is
        // asked by its name without the slash: `path` as the caller wrote it
        // (`d/`) sent the HEAD to the marker just deleted.
        //
        // The DELETE carries the ETag of the HEAD that saw the flag, so a
        // stub another client replaced with an ordinary blob in between is
        // refused (412) instead of deleted. A HEAD without an ETag leaves the
        // DELETE unconditional, as it was.
        match self.stat(&format!("/{blob_path}")).await {
            Ok(entry) if entry.is_dir => {
                let etag = entry.metadata.get("etag").map(String::as_str);
                self.delete_directory_blob(&blob_path, "directory blob", etag)
                    .await?
            }
            Ok(_) | Err(ProviderError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }

        Ok(())
    }

    /// DELETE the blob that stands for a directory (`what` names it in the
    /// error). A 404 is the normal case: most folders are prefixes only.
    async fn delete_directory_blob(
        &mut self,
        blob_path: &str,
        what: &str,
        if_match: Option<&str>,
    ) -> Result<(), ProviderError> {
        let url = self.blob_url(blob_path);
        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        if let Some(etag) = if_match {
            headers.insert(
                IF_MATCH,
                HeaderValue::from_str(etag)
                    .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
            );
        }
        let resp = self
            .send_with_auth_and_retry(reqwest::Method::DELETE, &url, headers, 0, None)
            .await?;
        let status = resp.status();
        // 412 under `If-Match` is ConditionNotMet: the blob is no longer the
        // one the check looked at. A lease answers 412 too, with its own code.
        let lease = resp
            .headers()
            .get("x-ms-error-code")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|code| code.starts_with("Lease"));
        if if_match.is_some() && status == reqwest::StatusCode::PRECONDITION_FAILED && !lease {
            return Err(ProviderError::Other(format!(
                "the {what} {blob_path} changed after it was checked, so it was not deleted"
            )));
        }
        if !status.is_success()
            && status.as_u16() != 202
            && status != reqwest::StatusCode::NOT_FOUND
        {
            return Err(ProviderError::Other(format!(
                "Delete of the {what} failed: {status}"
            )));
        }
        Ok(())
    }

    /// Build the full blob URL, with the blob name percent-encoded once per
    /// segment (a `/` stays a separator). The raw name used to go on the wire:
    /// a `#` cut the URL short, a `?` started the query and a literal `%41`
    /// was read as `A`, so a request (a delete included) could reach another
    /// blob. Shared Key signs `Url::path()` of this URL, which is the same
    /// encoded path the server receives; the service SAS signs the decoded
    /// name, as the spec asks (`create_share_link`).
    fn blob_url(&self, blob_path: &str) -> String {
        let endpoint = self.config.blob_endpoint();
        let path = blob_path.trim_start_matches('/');
        if path.is_empty() {
            format!("{}/{}", endpoint, self.config.container)
        } else {
            let encoded = path
                .split('/')
                .map(|segment| urlencoding::encode(segment).into_owned())
                .collect::<Vec<_>>()
                .join("/");
            format!("{}/{}/{}", endpoint, self.config.container, encoded)
        }
    }

    /// Build canonicalized headers string from a HeaderMap.
    /// Collects all `x-ms-*` headers, sorts them alphabetically,
    /// and formats as `headername:value\n`.
    fn build_canonical_headers(headers: &HeaderMap) -> String {
        let mut x_ms_headers: Vec<(String, String)> = Vec::new();
        for (name, value) in headers.iter() {
            let name_lower = name.as_str().to_lowercase();
            if name_lower.starts_with("x-ms-") {
                let val = value.to_str().unwrap_or("").trim().to_string();
                x_ms_headers.push((name_lower, val));
            }
        }
        x_ms_headers.sort_by(|a, b| a.0.cmp(&b.0));
        x_ms_headers
            .iter()
            .map(|(k, v)| format!("{}:{}\n", k, v))
            .collect::<String>()
    }

    /// The Shared Key string to sign (Authorize with Shared Key, Blob
    /// service): the verb, then Content-Encoding, Content-Language,
    /// Content-Length, Content-MD5, Content-Type, Date, If-Modified-Since,
    /// If-Match, If-None-Match, If-Unmodified-Since and Range, one line each,
    /// then the canonicalized `x-ms-` headers and resource.
    fn string_to_sign(
        &self,
        method: &str,
        url: &str,
        headers: &HeaderMap,
        content_length: u64,
    ) -> Result<String, ProviderError> {
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        // Build canonical headers dynamically (sorted, lowercased, all x-ms-* headers)
        let canonical_headers = Self::build_canonical_headers(headers);

        // Parse URL for canonicalized resource
        let parsed = url::Url::parse(url)
            .map_err(|e| ProviderError::Other(format!("Invalid URL: {}", e)))?;
        let path = parsed.path();
        let canonicalized_resource = format!("/{}{}", self.config.account_name, path);

        // Add query params (sorted)
        let mut query_parts: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.to_lowercase(), v.to_string()))
            .collect();
        query_parts.sort();
        let query_str = query_parts
            .iter()
            .map(|(k, v)| format!("\n{}:{}", k, v))
            .collect::<String>();

        // Shared Key signs If-Match, If-None-Match and Range in slots of their
        // own: a request that carries one (the ETag condition of a directory
        // stub's delete, the destination condition of a rename's Copy Blob,
        // the Range of a resumed download) and signs its slot empty is
        // refused with 403.
        let header = |name: reqwest::header::HeaderName| {
            headers
                .get(name)
                .and_then(|v: &HeaderValue| v.to_str().ok())
                .unwrap_or("")
        };
        Ok(format!(
            "{}\n\n\n{}\n\n{}\n\n\n{}\n{}\n\n{}\n{}{}{}",
            method,
            if content_length > 0 {
                content_length.to_string()
            } else {
                String::new()
            },
            content_type,
            header(IF_MATCH),
            header(IF_NONE_MATCH),
            header(RANGE),
            canonical_headers,
            canonicalized_resource,
            query_str,
        ))
    }

    /// Add SAS token or Shared Key auth to request
    fn sign_request(
        &self,
        method: &str,
        url: &str,
        headers: &HeaderMap,
        content_length: u64,
    ) -> Result<String, ProviderError> {
        if let Some(ref sas) = self.config.sas_token {
            // SAS token appended to URL
            let separator = if url.contains('?') { "&" } else { "?" };
            return Ok(format!("{}{}{}", url, separator, sas.expose_secret()));
        }

        let string_to_sign = self.string_to_sign(method, url, headers, content_length)?;

        let key_bytes = BASE64
            .decode(self.config.access_key.expose_secret())
            .map_err(|e| ProviderError::Other(format!("Invalid access key: {}", e)))?;

        let mut mac = HmacSha256::new_from_slice(&key_bytes)
            .map_err(|e| ProviderError::Other(format!("HMAC error: {}", e)))?;
        mac.update(string_to_sign.as_bytes());
        let signature = BASE64.encode(mac.finalize().into_bytes());

        Ok(format!(
            "SharedKey {}:{}",
            self.config.account_name, signature
        ))
    }

    /// Rename or replace by Copy Blob, polled to completion when the copy
    /// is asynchronous, then a delete of the source (Azure has no rename).
    /// With `overwrite` false the copy carries `If-None-Match: *`, so the
    /// server refuses an existing destination (the `rename` contract); with
    /// it true the copy lands over it (the `replace` contract).
    async fn copy_then_delete(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<(), ProviderError> {
        // Without its trailing slash: `d/` names the blob `d/`, the marker
        // `mkdir` writes, which no listing shows. A file copied there was
        // invisible and went with the folder; the prefix check below probed
        // `d//` and found nothing.
        let from_blob = self
            .resolve_blob_path(from)
            .trim_end_matches('/')
            .to_string();
        let to_blob = self.resolve_blob_path(to).trim_end_matches('/').to_string();
        // Onto itself a copy-then-delete would delete the only copy.
        if from_blob == to_blob {
            return Ok(());
        }

        // A folder is only a prefix: no blob holds its name, so the copy
        // condition below finds none and the copy would put a blob named
        // like the folder beside it. A rename may not take a folder's name,
        // and a replace puts a file only in place of a file.
        if self.is_a_folder(&to_blob).await? {
            if !overwrite {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            super::refuse_replace_across_types(to, false, true)?;
        }

        let source_url = self.blob_url(&from_blob);
        let dest_url = self.blob_url(&to_blob);

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        headers.insert(
            "x-ms-copy-source",
            HeaderValue::from_str(&source_url)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        // Azure requires explicit Content-Length: 0 for PUT Copy Blob
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        // The trait promises no overwrite, and Copy Blob replaces the
        // destination. The destination condition makes the server refuse an
        // existing blob in the same request that copies, so there is no
        // window between a look and the write.
        if !overwrite {
            headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
        }

        // AZ-005: Use retry for copy request
        let resp = self
            .send_with_auth_and_retry(reqwest::Method::PUT, &dest_url, headers, 0, None)
            .await?;

        if !overwrite
            && matches!(
                resp.status(),
                reqwest::StatusCode::PRECONDITION_FAILED | reqwest::StatusCode::CONFLICT
            )
        {
            return Err(ProviderError::AlreadyExists(to.to_string()));
        }
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            // No blob by that name. A folder (only a prefix, with or without
            // the marker `mkdir` writes) is not something Copy Blob moves:
            // "Copy failed: 404" hid that.
            if self.is_a_folder(&from_blob).await? {
                return Err(ProviderError::NotSupported(format!(
                    "{from} is a folder, and on Azure a rename moves one blob: renaming a \
                     folder is not supported"
                )));
            }
            return Err(ProviderError::NotFound(from.to_string()));
        }
        if !resp.status().is_success() {
            return Err(ProviderError::Other(format!(
                "Copy failed: {}",
                resp.status()
            )));
        }

        // AZ-016: may be async for large blobs. Only a confirmed copy lets
        // the source be deleted below.
        match copy_answer(&resp) {
            CopyAnswer::Done => {}
            CopyAnswer::Pending { copy_id } => {
                debug!("Azure copy is async (pending), polling for completion");
                self.poll_copy_status(&dest_url, &copy_id, &super::NoopServerCopyObserver)
                    .await?;
            }
            CopyAnswer::Unconfirmed(why) => return Err(ProviderError::Other(why)),
        }

        // Delete original only after copy is confirmed: the blob copied, by
        // the same name. With its trailing slash `from` named the folder
        // marker `a.txt/`: a 404 left two copies, or the marker went while
        // the source stayed.
        self.delete(&format!("/{from_blob}")).await?;

        Ok(())
    }

    /// Whether a folder is at `blob`: Azure has none, only blobs named under
    /// `blob/` (the marker `mkdir` writes included), so one listing of that
    /// prefix answers.
    async fn is_a_folder(&self, blob: &str) -> Result<bool, ProviderError> {
        // Azure may answer a page with no blob and a continuation marker, so
        // an empty page is "not yet", and only the last one is "no".
        let mut marker = String::new();
        loop {
            let body = self.list_one_blob_under(blob, &marker).await?;
            if lists_a_blob(&body) {
                return Ok(true);
            }
            match Self::parse_blob_list(&body, "")?.1 {
                Some(next) if !next.is_empty() => marker = next,
                _ => return Ok(false),
            }
        }
    }

    /// One `comp=list` page of at most one blob under `blob/`, from `marker`.
    async fn list_one_blob_under(&self, blob: &str, marker: &str) -> Result<String, ProviderError> {
        let mut url = format!(
            "{}/{}?restype=container&comp=list&prefix={}&maxresults=1",
            self.config.blob_endpoint(),
            self.config.container,
            urlencoding::encode(&format!("{blob}/"))
        );
        if !marker.is_empty() {
            url.push_str(&format!("&marker={}", urlencoding::encode(marker)));
        }
        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        let resp = self
            .send_with_auth_and_retry(reqwest::Method::GET, &url, headers, 0, None)
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Listing {blob}/ failed ({status}): {}",
                parse_azure_xml_error(&body)
            )));
        }
        resp.text()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.without_url().to_string()))
    }

    /// AZ-005/AZ-006: Send a request with retry logic for transient errors (429/5xx).
    /// Handles both SAS token and Shared Key auth modes.
    /// Note: This cannot be used for streaming uploads (Put Blob with body) because
    /// `send_with_retry` clones the request body, which only works for byte bodies.
    async fn send_with_auth_and_retry(
        &self,
        method: reqwest::Method,
        url: &str,
        headers: HeaderMap,
        content_length: u64,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response, ProviderError> {
        let auth = self.sign_request(method.as_str(), url, &headers, content_length)?;

        let actual_url = if self.config.sas_token.is_some() {
            &auth
        } else {
            url
        };

        let mut builder = self.client.request(method.clone(), actual_url);
        let mut final_headers = headers.clone();
        if self.config.sas_token.is_none() {
            final_headers.insert(
                "Authorization",
                HeaderValue::from_str(&auth)
                    .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
            );
        }
        builder = builder.headers(final_headers);
        // Refcounted payload: every attempt clones a pointer, and under a speed
        // limit the body is paced (Put Block, Put Blob and every other raw
        // body land here), so the upload cap holds on Azure too.
        let body: Option<bytes::Bytes> = body.map(bytes::Bytes::from);
        let request = builder.build().map_err(|e| {
            ProviderError::NetworkError(format!("Failed to build request: {}", e.without_url()))
        })?;
        let client = self.client.clone();
        let sent = super::send_with_retry_replayable(
            &self.client,
            move || {
                let mut req = reqwest::RequestBuilder::from_parts(
                    client.clone(),
                    request
                        .try_clone()
                        .expect("azure request has no stream body"),
                );
                if let Some(payload) = &body {
                    req = req.body(crate::transfer_dag::throttle::owned_body_bytes(
                        payload.clone(),
                        crate::transfer_dag::governor::TransferDirection::Upload,
                    ));
                }
                req
            },
            &azure_retry_config(),
        )
        .await;
        super::copy_stop::refusal_kept(&sent)?;
        sent.map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))
    }

    /// Parse XML blob list response using quick-xml event-based parser.
    /// Returns (items, next_marker) where next_marker is Some if pagination continues.
    /// Parse one page of a `comp=list` response.
    ///
    /// `strip_prefix` MUST be the blob prefix the request was issued with (the
    /// `&prefix=` query value), not the provider's `current_prefix`: Azure
    /// echoes every `<Name>` as a full path from the container root, so the
    /// listed prefix is what makes an entry relative. Using `current_prefix`
    /// instead made every one-shot `ls /a/b` (CLI, MCP, first GUI call, sync
    /// scan) return an empty directory, because each blob still carried a `/`
    /// and was dropped by the depth filter below.
    ///
    /// Directory classification matches `stat`. `ResourceType` (List Blobs,
    /// version 2020-10-02 and later, inside `Properties`) wins. Otherwise
    /// `hdi_isfolder=true` in `Metadata` is a directory. That metadata is
    /// absent unless the request sent `include=metadata`. Size is never
    /// enough. A `BlobPrefix` and a directory blob of the same name collapse
    /// to one directory; a file that only shares the display name stays.
    /// The items of one page and the marker of the next. A page that is cut off
    /// or is not well-formed is an error, not a shorter page: a copy or a sync
    /// would take the blobs it lost for blobs that do not exist.
    fn parse_blob_list(
        xml: &str,
        strip_prefix: &str,
    ) -> Result<(Vec<BlobItem>, Option<String>), ProviderError> {
        let mut items = Vec::new();
        let mut directories = HashMap::new();
        let mut next_marker: Option<String> = None;

        let mut reader = Reader::from_str(xml);
        // No trim_text: blob-name fragments around XML entities must
        // survive intact (entity-adjacent spaces are part of the name).
        reader.config_mut().trim_text(false);

        // State machine for XML parsing
        #[derive(PartialEq)]
        enum ParseState {
            Root,
            BlobPrefix,
            BlobPrefixName,
            Blob,
            BlobName,
            BlobProperties,
            BlobContentLength,
            BlobLastModified,
            BlobResourceType,
            BlobMetadata,
            BlobMetaValue,
            NextMarker,
        }

        let mut state = ParseState::Root;
        let mut current_name = String::new();
        let mut current_size = String::new();
        let mut current_modified: Option<String> = None;
        let mut current_resource_type: Option<String> = None;
        let mut hdi_isfolder: Option<bool> = None;
        let mut current_meta_key = String::new();
        let mut current_meta_value = String::new();
        let mut in_blob = false;
        let mut in_prefix = false;
        let mut in_metadata = false;
        // Depth of the `<Metadata>` container. A user key may itself be
        // named `Metadata`, so the container closes only when this returns
        // to zero. Later keys must not be read as blob fields.
        let mut metadata_depth: u32 = 0;
        let mut buf = Vec::new();
        let mut completeness = ListingCompleteness::default();

        loop {
            let event = reader.read_event_into(&mut buf);
            completeness.see(&event)?;
            match event {
                Ok(Event::Start(ref e)) => {
                    let owned = e.name();
                    let tag = owned.as_ref();
                    // Metadata keys are element names (`hdi_isfolder`), so they
                    // must not be read as blob properties.
                    if in_metadata {
                        metadata_depth = metadata_depth.saturating_add(1);
                        state = ParseState::BlobMetaValue;
                        current_meta_key = tag.to_string();
                        current_meta_value.clear();
                    } else {
                        match tag {
                            "BlobPrefix" => {
                                state = ParseState::BlobPrefix;
                                in_prefix = true;
                                in_blob = false;
                                current_name.clear();
                            }
                            "Blob" => {
                                state = ParseState::Blob;
                                in_blob = true;
                                in_prefix = false;
                                current_name.clear();
                                current_size.clear();
                                current_modified = None;
                                current_resource_type = None;
                                hdi_isfolder = None;
                                current_meta_key.clear();
                                current_meta_value.clear();
                                in_metadata = false;
                                metadata_depth = 0;
                            }
                            "Name" if in_prefix => {
                                state = ParseState::BlobPrefixName;
                            }
                            "Name" if in_blob => {
                                state = ParseState::BlobName;
                            }
                            "Properties" if in_blob => {
                                state = ParseState::BlobProperties;
                            }
                            "Content-Length" if in_blob => {
                                state = ParseState::BlobContentLength;
                                current_size.clear();
                            }
                            "Last-Modified" if in_blob => {
                                state = ParseState::BlobLastModified;
                            }
                            "ResourceType" if in_blob => {
                                state = ParseState::BlobResourceType;
                                current_resource_type = Some(String::new());
                            }
                            "Metadata" if in_blob => {
                                state = ParseState::BlobMetadata;
                                in_metadata = true;
                                metadata_depth = 1;
                            }
                            "NextMarker" => {
                                state = ParseState::NextMarker;
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Event::Text(ref e)) => {
                    let text = e.as_ref().to_string();
                    // Skip indentation-only fragments, but preserve
                    // whitespace while a blob/prefix <Name> is open: there
                    // it is payload (e.g. `a&amp; &amp;b.txt`).
                    if text.trim().is_empty()
                        && !matches!(
                            state,
                            ParseState::BlobName
                                | ParseState::BlobPrefixName
                                | ParseState::BlobResourceType
                                | ParseState::BlobMetaValue
                        )
                    {
                        buf.clear();
                        continue;
                    }
                    match state {
                        ParseState::BlobPrefixName => {
                            current_name.push_str(&text);
                        }
                        ParseState::BlobName => {
                            current_name.push_str(&text);
                        }
                        ParseState::BlobContentLength => {
                            current_size.push_str(&text);
                        }
                        ParseState::BlobLastModified => {
                            current_modified
                                .get_or_insert_with(String::new)
                                .push_str(&text);
                        }
                        ParseState::BlobResourceType => {
                            current_resource_type
                                .get_or_insert_with(String::new)
                                .push_str(&text);
                        }
                        ParseState::BlobMetaValue => {
                            current_meta_value.push_str(&text);
                        }
                        ParseState::NextMarker => {
                            next_marker.get_or_insert_with(String::new).push_str(&text);
                        }
                        _ => {}
                    }
                }
                Ok(Event::GeneralRef(ref e)) => {
                    if let Some(ch) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                        match state {
                            ParseState::BlobPrefixName | ParseState::BlobName => {
                                current_name.push_str(&ch);
                            }
                            ParseState::BlobContentLength => {
                                current_size.push_str(&ch);
                            }
                            ParseState::BlobLastModified => {
                                current_modified
                                    .get_or_insert_with(String::new)
                                    .push_str(&ch);
                            }
                            ParseState::BlobResourceType => {
                                current_resource_type
                                    .get_or_insert_with(String::new)
                                    .push_str(&ch);
                            }
                            ParseState::BlobMetaValue => {
                                current_meta_value.push_str(&ch);
                            }
                            ParseState::NextMarker => {
                                next_marker.get_or_insert_with(String::new).push_str(&ch);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Event::End(ref e)) => {
                    let owned = e.name();
                    let tag = owned.as_ref();
                    if in_metadata {
                        metadata_depth = metadata_depth.saturating_sub(1);
                        if metadata_depth > 0 {
                            if current_meta_key.eq_ignore_ascii_case("hdi_isfolder") {
                                hdi_isfolder =
                                    Some(current_meta_value.trim().eq_ignore_ascii_case("true"));
                            }
                            state = ParseState::BlobMetadata;
                        } else {
                            in_metadata = false;
                            state = ParseState::Blob;
                        }
                    } else {
                        match tag {
                            "BlobPrefix" if in_prefix => {
                                if let Some(relative) =
                                    listing_child_name(&current_name, strip_prefix, true)
                                {
                                    push_listing_item(
                                        &mut items,
                                        &mut directories,
                                        BlobItem {
                                            name: relative,
                                            size: 0,
                                            last_modified: None,
                                            is_prefix: true,
                                        },
                                    );
                                }
                                in_prefix = false;
                                state = ParseState::Root;
                            }
                            "Blob" if in_blob => {
                                if let Some(relative) =
                                    listing_child_name(&current_name, strip_prefix, false)
                                {
                                    push_listing_item(
                                        &mut items,
                                        &mut directories,
                                        BlobItem {
                                            name: relative,
                                            size: current_size.trim().parse().unwrap_or(0),
                                            last_modified: current_modified
                                                .as_ref()
                                                .map(|modified| modified.trim().to_string()),
                                            is_prefix: blob_lists_as_directory(
                                                current_resource_type.as_deref(),
                                                hdi_isfolder,
                                            ),
                                        },
                                    );
                                }
                                in_blob = false;
                                in_metadata = false;
                                metadata_depth = 0;
                                state = ParseState::Root;
                            }
                            "Name" => {
                                if in_prefix {
                                    state = ParseState::BlobPrefix;
                                } else if in_blob {
                                    state = ParseState::Blob;
                                }
                            }
                            "Properties" if in_blob => {
                                state = ParseState::Blob;
                            }
                            "Content-Length" | "Last-Modified" | "ResourceType" if in_blob => {
                                state = ParseState::BlobProperties;
                            }
                            "NextMarker" => {
                                state = ParseState::Root;
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Event::Eof) => break,
                _ => {}
            }
            buf.clear();
        }

        Ok((items, next_marker.map(|m| m.trim().to_string())))
    }

    fn resolve_blob_path(&self, path: &str) -> String {
        if path == "." || path.is_empty() {
            self.current_prefix.clone()
        } else if path.starts_with('/') {
            path.trim_start_matches('/').to_string()
        } else if self.current_prefix.is_empty() {
            path.to_string()
        } else {
            format!("{}{}", self.current_prefix, path)
        }
    }

    /// Execute a paginated blob list request, returning all items across pages.
    /// AZ-004: Checks HTTP status before attempting XML parsing.
    /// AZ-005: Uses retry logic for transient errors.
    async fn list_blobs_paginated(
        &self,
        base_url: &str,
        strip_prefix: &str,
    ) -> Result<Vec<BlobItem>, ProviderError> {
        let mut all_items = Vec::new();
        let mut directories = HashMap::new();
        let mut marker: Option<String> = None;

        loop {
            let url = match &marker {
                Some(m) => format!("{}&marker={}", base_url, urlencoding::encode(m)),
                None => base_url.to_string(),
            };

            let mut headers = HeaderMap::new();
            let now = chrono::Utc::now()
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string();
            headers.insert(
                "x-ms-date",
                HeaderValue::from_str(&now)
                    .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
            );
            headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

            let resp = self
                .send_with_auth_and_retry(reqwest::Method::GET, &url, headers, 0, None)
                .await?;

            // AZ-004: Check HTTP status before parsing XML
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(ProviderError::ServerError(format!(
                    "List blobs failed (HTTP {}): {}",
                    status.as_u16(),
                    parse_azure_xml_error(&body)
                )));
            }

            let body = resp
                .text()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.without_url().to_string()))?;

            let (items, next_marker) = Self::parse_blob_list(&body, strip_prefix)?;
            // The same directory can be a blob on one page and a BlobPrefix
            // on the next. Collapse those, and only those.
            for item in items {
                push_listing_item(&mut all_items, &mut directories, item);
            }

            match next_marker {
                Some(m) if !m.is_empty() => {
                    marker = Some(m);
                }
                _ => break,
            }
        }

        Ok(all_items)
    }

    /// AZ-001: Upload a single block via Put Block API.
    /// PUT /{container}/{blob}?comp=block&blockid={base64_id}
    async fn put_block(
        &self,
        blob_url: &str,
        block_id: &str,
        data: Vec<u8>,
    ) -> Result<(), ProviderError> {
        let encoded_block_id = urlencoding::encode(block_id);
        let url = format!("{}?comp=block&blockid={}", blob_url, encoded_block_id);
        let data_len = data.len() as u64;

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        headers.insert(CONTENT_LENGTH, HeaderValue::from(data_len));

        let resp = self
            .send_with_auth_and_retry(reqwest::Method::PUT, &url, headers, data_len, Some(data))
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let retry_header = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format_azure_error(
                "Put Block failed",
                status,
                &body,
                retry_header.as_deref(),
            )));
        }

        Ok(())
    }

    /// AZ-001: Commit blocks via Put Block List API.
    /// PUT /{container}/{blob}?comp=blocklist with XML body listing all block IDs.
    async fn put_block_list(
        &self,
        blob_url: &str,
        block_ids: &[String],
    ) -> Result<(), ProviderError> {
        let url = format!("{}?comp=blocklist", blob_url);

        // Build XML body: <BlockList><Latest>{id}</Latest>...</BlockList>
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<BlockList>");
        for id in block_ids {
            xml.push_str(&format!("<Latest>{}</Latest>", id));
        }
        xml.push_str("</BlockList>");

        let body_bytes = xml.into_bytes();
        let body_len = body_bytes.len() as u64;

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body_len));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/xml"));

        let resp = self
            .send_with_auth_and_retry(
                reqwest::Method::PUT,
                &url,
                headers,
                body_len,
                Some(body_bytes),
            )
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let retry_header = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format_azure_error(
                "Put Block List failed",
                status,
                &body,
                retry_header.as_deref(),
            )));
        }

        Ok(())
    }

    /// The zero-byte marker blob `path/` that keeps a folder. With
    /// `only_if_absent` it is written only where nothing is (`If-None-Match:
    /// *`): a marker another writer put there meanwhile is left untouched
    /// ([`ProviderError::AlreadyExists`]); without it an existing marker is
    /// already the folder.
    async fn put_marker(&self, path: &str, only_if_absent: bool) -> Result<(), ProviderError> {
        // Azure Blob Storage doesn't have real directories.
        // Create a zero-byte marker blob with trailing "/" to preserve empty directories
        // (same pattern as S3). The marker is visible in listing but ignored by most tools.
        let blob_path = format!("{}/", self.resolve_blob_path(path).trim_end_matches('/'));
        let url = self.blob_url(&blob_path);

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        headers.insert("x-ms-blob-type", HeaderValue::from_static("BlockBlob"));
        headers.insert(CONTENT_LENGTH, HeaderValue::from(0u64));
        if only_if_absent {
            headers.insert("If-None-Match", HeaderValue::from_static("*"));
        }

        let resp = self
            .send_with_auth_and_retry(reqwest::Method::PUT, &url, headers, 0, Some(Vec::new()))
            .await?;

        let status = resp.status();
        if only_if_absent && !status.is_success() {
            let code = error_code_of(&resp);
            let body = resp.text().await.unwrap_or_default();
            return Err(conditional_write_error(
                "Writing the folder marker",
                &format!("{path}/"),
                status.as_u16(),
                code.as_deref(),
                &body,
            ));
        }
        if status.is_success() || status.as_u16() == 409 {
            // 409 Conflict = already exists
            Ok(())
        } else {
            Err(ProviderError::ServerError(format!(
                "mkdir marker failed: {}",
                status
            )))
        }
    }

    /// Copy Blob `from` onto `to`, awaited when the service leaves it
    /// pending. With `only_if_absent` the request carries
    /// `If-None-Match: *`, so a blob another writer put at `to` meanwhile is
    /// never overwritten ([`ProviderError::AlreadyExists`]). Once the service
    /// accepted the copy, a failure to confirm it is a partial copy: the
    /// destination may already hold it, so it is never retried another way.
    /// A Stop asked of `observer` ends that wait as `Cancelled`; the accepted
    /// job is not told to it, as the caller goes on using this provider.
    async fn copy_blob(
        &self,
        from: &str,
        to: &str,
        only_if_absent: bool,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        if let Some(pending) = self.start_copy_blob(from, to, only_if_absent).await? {
            pending.confirm(observer).await?;
        }
        Ok(())
    }

    /// One Copy Blob request. A copy the service leaves pending comes back as
    /// the [`PendingBlobCopy`] still to confirm; `None` is a finished copy.
    async fn start_copy_blob(
        &self,
        from: &str,
        to: &str,
        only_if_absent: bool,
    ) -> Result<Option<PendingBlobCopy>, ProviderError> {
        let from_path = self.resolve_blob_path(from);
        let to_path = self.resolve_blob_path(to);
        let source_url = self.blob_url(&from_path);
        let dest_url = self.blob_url(&to_path);

        let now = chrono::Utc::now();
        let date_str = now.format("%a, %d %b %Y %H:%M:%S GMT").to_string();

        let mut headers = HeaderMap::new();
        headers.insert("x-ms-date", HeaderValue::from_str(&date_str).unwrap());
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        // x-ms-copy-source points to the source blob URL
        headers.insert(
            "x-ms-copy-source",
            HeaderValue::from_str(&source_url)
                .map_err(|e| ProviderError::Other(format!("Invalid source URL: {}", e)))?,
        );
        // Azure requires Content-Length: 0 for Copy Blob
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        if only_if_absent {
            headers.insert("If-None-Match", HeaderValue::from_static("*"));
        }

        let resp = self
            .send_with_auth_and_retry(reqwest::Method::PUT, &dest_url, headers, 0, None)
            .await?;

        let status = resp.status();
        if only_if_absent && !status.is_success() {
            let code = error_code_of(&resp);
            let body = resp.text().await.unwrap_or_default();
            return Err(conditional_write_error(
                "Copy Blob",
                to,
                status.as_u16(),
                code.as_deref(),
                &body,
            ));
        }
        if status.is_success() || status.as_u16() == 202 {
            // A pending copy is still running on the service, and a blob
            // being copied is not the copy yet. One the service accepted but
            // does not confirm may have been written all the same.
            match copy_answer(&resp) {
                CopyAnswer::Done => Ok(None),
                CopyAnswer::Pending { copy_id } => Ok(Some(PendingBlobCopy {
                    reader: self.clone(),
                    dest_url,
                    copy_id,
                })),
                CopyAnswer::Unconfirmed(why) => Err(ProviderError::PartialCopy(why)),
            }
        } else {
            let body = resp.text().await.unwrap_or_default();
            Err(ProviderError::ServerError(format!(
                "Copy Blob failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )))
        }
    }

    /// Every blob under the folder `from`, walked through the listing (each
    /// child checked to be inside it, as for the recursive delete), copied to
    /// the same place under `to`; each sub-folder gets its marker, so empty
    /// folders come along. A path with no blob under it and no marker is not
    /// found, not an empty success.
    async fn copy_folder_blobs(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        self.copy_folder_blobs_unwithheld(from, to, observer)
            .await
            .map_err(|e| self.withhold_session_in(folder_read_error(from, e)))
    }

    /// `text` with this session's SAS token, its signature alone, and the
    /// account key withheld. A blob name can hold any bytes, a reflected
    /// token included, and copy diagnostics reach the Activity Log and the
    /// webview.
    fn withhold_session(&self, text: &str) -> String {
        super::server_copy_progress::diagnostic_without(text, &self.session_secrets())
    }

    /// What a copy diagnostic must not show.
    fn session_secrets(&self) -> Vec<String> {
        let mut secrets = Vec::new();
        if let Some(token) = &self.config.sas_token {
            let token = token.expose_secret().trim_start_matches('?');
            secrets.push(token.to_string());
            let signature = token.split('&').find_map(|pair| pair.strip_prefix("sig="));
            if let Some(signature) = signature {
                secrets.push(signature.to_string());
                if let Ok(decoded) = urlencoding::decode(signature) {
                    secrets.push(decoded.into_owned());
                }
            }
        }
        secrets.push(self.config.access_key.expose_secret().to_string());
        secrets
    }

    /// [`Self::withhold_session`] over the text an error carries.
    fn withhold_session_in(&self, error: ProviderError) -> ProviderError {
        use ProviderError::*;
        match error {
            ServerError(m) => ServerError(self.withhold_session(&m)),
            Other(m) => Other(self.withhold_session(&m)),
            InvalidPath(m) => InvalidPath(self.withhold_session(&m)),
            ParseError(m) => ParseError(self.withhold_session(&m)),
            NotFound(m) => NotFound(self.withhold_session(&m)),
            AlreadyExists(m) => AlreadyExists(self.withhold_session(&m)),
            PartialCopy(m) => PartialCopy(super::server_copy_progress::partial_copy_without(
                &m,
                &self.session_secrets(),
            )),
            CopyRefused(m) => CopyRefused(self.withhold_session(&m)),
            ConnectionFailed(m) => ConnectionFailed(self.withhold_session(&m)),
            NetworkError(m) => NetworkError(self.withhold_session(&m)),
            TransferFailed(m) => TransferFailed(self.withhold_session(&m)),
            other => other,
        }
    }

    /// Logs a stopped folder copy, and `during` which blob. The names can
    /// repeat a session value, so the line is withheld too; it is returned so
    /// that a test can read what was logged.
    fn log_stopped_copy(
        &self,
        source: &str,
        copied: usize,
        total: usize,
        during: Option<&str>,
    ) -> String {
        let during = during.map_or(String::new(), |name| format!(", while copying {name}"));
        let line = self.withhold_session(&format!(
            "Server copy of {source} stopped after {copied} of {total} objects{during}"
        ));
        info!("{line}");
        line
    }

    async fn copy_folder_blobs_unwithheld(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        let source = self.resolve_blob_path(from).trim_matches('/').to_string();
        let target = self.resolve_blob_path(to).trim_matches('/').to_string();
        if source.is_empty() {
            return Err(ProviderError::InvalidPath(
                "Refusing to copy the whole container".into(),
            ));
        }
        if target == source || target.starts_with(&format!("{source}/")) {
            return Err(ProviderError::InvalidPath(format!(
                "Cannot copy {source} into itself ({target})"
            )));
        }
        // A copy onto an existing blob, folder marker or folder would merge
        // the two and overwrite what they share: refused before any write.
        if self.exists(&format!("/{target}")).await?
            || self.exists(&format!("/{target}/")).await?
            || !self.list(&format!("/{target}")).await?.is_empty()
        {
            return Err(ProviderError::AlreadyExists(format!(
                "{target} already exists, and copying a folder into it would merge the two: nothing was copied"
            )));
        }
        // Each folder with the bytes its own marker blob holds: a blob named
        // `d/` can have content, which an empty marker would lose.
        let mut folders: Vec<(String, u64)> = Vec::new();
        let mut blobs: Vec<(String, u64)> = Vec::new();
        let mut pending = vec![String::new()];
        while let Some(relative) = pending.pop() {
            let folder = if relative.is_empty() {
                format!("/{source}")
            } else {
                format!("/{source}/{relative}")
            };
            let entries = crate::sync_core::listing_to_remove(&folder, self.list(&folder).await?)?;
            for entry in entries {
                let inside = entry
                    .path
                    .trim_start_matches('/')
                    .strip_prefix(&format!("{source}/"))
                    .map(str::to_string)
                    .ok_or_else(|| {
                        ProviderError::InvalidPath(format!(
                            "{} is listed under {folder} but is not inside it",
                            entry.path
                        ))
                    })?;
                if entry.is_walkable_dir() {
                    pending.push(inside);
                } else {
                    blobs.push((inside, entry.size));
                }
            }
            let marker = match self.stat(&format!("{folder}/")).await {
                Ok(marker) => marker.size,
                Err(ProviderError::NotFound(_)) => 0,
                Err(error) => return Err(error),
            };
            folders.push((relative, marker));
        }
        // Nothing listed: the folder is its `<source>/` marker or its
        // directory stub, or it does not exist. A plain blob of that name is
        // a file, not the folder.
        if blobs.is_empty() && folders.len() == 1 && !self.exists(&format!("/{source}/")).await? {
            match self.stat(&format!("/{source}")).await {
                Ok(stub) if stub.is_dir => {}
                Ok(_) | Err(ProviderError::NotFound(_)) => {
                    return Err(ProviderError::NotFound(from.to_string()));
                }
                Err(error) => return Err(error),
            }
        }
        // The markers are objects the copy writes, counted like the blobs:
        // a Stop after one of them says the destination holds it.
        let total = folders.len() + blobs.len();
        let bytes = folders.iter().chain(&blobs).map(|(_, size)| size).sum();
        observer.planned(total as u64, Some(bytes));
        let mut copied = 0;
        for (folder, content) in &folders {
            if observer.should_stop() {
                self.log_stopped_copy(&source, copied, total, None);
                return Err(ProviderError::Cancelled);
            }
            let path = if folder.is_empty() {
                format!("/{target}")
            } else {
                format!("/{target}/{folder}")
            };
            // Written only where nothing is: the emptiness check above does
            // not reserve the destination against another writer.
            let marked = if *content > 0 {
                let marker = if folder.is_empty() {
                    format!("/{source}/")
                } else {
                    format!("/{source}/{folder}/")
                };
                self.copy_blob(&marker, &format!("{path}/"), true, observer)
                    .await
            } else {
                self.put_marker(&path, true).await
            };
            if matches!(marked, Err(ProviderError::Cancelled)) {
                self.log_stopped_copy(&source, copied, total, None);
                return Err(ProviderError::Cancelled);
            }
            if let Err(error) = marked {
                return Err(partial_blob_copy(
                    copied, total, &source, &target, &path, error,
                ));
            }
            copied += 1;
            observer.object_done(&self.withhold_session(&format!("{path}/")), Some(*content));
        }
        for (inside, size) in &blobs {
            if observer.should_stop() {
                self.log_stopped_copy(&source, copied, total, None);
                return Err(ProviderError::Cancelled);
            }
            let name = format!("{source}/{inside}");
            let outcome = self
                .copy_blob(
                    &format!("/{name}"),
                    &format!("/{target}/{inside}"),
                    true,
                    observer,
                )
                .await;
            // A Stop while the service copies this blob is a stop, not a
            // failed copy.
            if matches!(outcome, Err(ProviderError::Cancelled)) {
                self.log_stopped_copy(&source, copied, total, Some(&name));
                return Err(ProviderError::Cancelled);
            }
            if let Err(error) = outcome {
                return Err(partial_blob_copy(
                    copied, total, &source, &target, &name, error,
                ));
            }
            copied += 1;
            observer.object_done(&self.withhold_session(&name), Some(*size));
        }
        Ok(())
    }

    /// AZ-016: Poll copy status until completion or timeout. `copy_id` is the
    /// `x-ms-copy-id` the Copy Blob answer named: the destination must still
    /// be that copy, so a blob another writer put there in between, or one
    /// that carries no copy status at all, does not confirm it.
    /// Azure Copy Blob can be async for large blobs: must confirm completion before deleting source.
    /// A Stop ends the wait, even during a read, not the copy, which is told
    /// to `observer`.
    async fn poll_copy_status(
        &self,
        dest_url: &str,
        copy_id: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        let timeout = std::time::Duration::from_secs(COPY_POLL_TIMEOUT_SECS);
        self.poll_copy_status_within(dest_url, copy_id, observer, timeout)
            .await
    }

    /// [`Self::poll_copy_status`] with its bound given, which holds for a read
    /// that does not answer too.
    async fn poll_copy_status_within(
        &self,
        dest_url: &str,
        copy_id: &str,
        observer: &dyn super::ServerCopyObserver,
        timeout: std::time::Duration,
    ) -> Result<(), ProviderError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let timed_out = || {
            ProviderError::Other(format!(
                "Copy operation timed out after {}s",
                timeout.as_secs()
            ))
        };

        loop {
            if observer.should_stop() {
                observer.server_job_continues();
                return Err(ProviderError::Cancelled);
            }
            if tokio::time::Instant::now() > deadline {
                return Err(timed_out());
            }

            let mut headers = HeaderMap::new();
            let now = chrono::Utc::now()
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string();
            headers.insert(
                "x-ms-date",
                HeaderValue::from_str(&now)
                    .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
            );
            headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

            // Only a read is dropped when the wait ends during it.
            let read = tokio::select! {
                biased;
                () = super::copy_stop::stop_asked(observer) => Err(ProviderError::Cancelled),
                read = tokio::time::timeout_at(
                    deadline,
                    self.send_with_auth_and_retry(reqwest::Method::HEAD, dest_url, headers, 0, None),
                ) => read.unwrap_or_else(|_| Err(timed_out())),
            };
            let resp = match read {
                // A Stop during the read, or while a refused one waited to be sent
                // again: the service goes on with the copy all the same.
                Err(ProviderError::Cancelled) => {
                    observer.server_job_continues();
                    return Err(ProviderError::Cancelled);
                }
                other => other?,
            };

            if !resp.status().is_success() {
                return Err(ProviderError::Other(format!(
                    "Copy status check failed: HTTP {}",
                    resp.status()
                )));
            }

            let seen = copy_id_of(&resp);
            let status_named = resp.headers().contains_key("x-ms-copy-status");
            if seen.as_deref() != Some(copy_id) || !status_named {
                return Err(ProviderError::Other(
                    "The copy could not be confirmed: the destination blob is no longer the copy that was started (another write replaced it)".to_string(),
                ));
            }
            let copy_status = resp
                .headers()
                .get("x-ms-copy-status")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim()
                .to_lowercase();

            match copy_status.as_str() {
                "success" => return Ok(()),
                "failed" => {
                    let desc = resp
                        .headers()
                        .get("x-ms-copy-status-description")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("unknown reason");
                    return Err(ProviderError::Other(format!("Azure copy failed: {}", desc)));
                }
                "aborted" => {
                    return Err(ProviderError::Other("Azure copy was aborted".to_string()));
                }
                "pending" => {
                    debug!(
                        "Azure copy still pending, polling again in {}ms",
                        COPY_POLL_INTERVAL_MS
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(COPY_POLL_INTERVAL_MS))
                        .await;
                }
                // Only `success` confirms: a rename deletes its source on it.
                _ => {
                    return Err(ProviderError::Other(
                        "The copy could not be confirmed: the service reports a copy status this client does not know".to_string(),
                    ));
                }
            }
        }
    }
}

/// A Copy Blob the service accepted and left pending.
struct PendingBlobCopy {
    /// Reads the copy's status, so the provider itself is free meanwhile.
    reader: AzureProvider,
    dest_url: String,
    copy_id: String,
}

impl PendingBlobCopy {
    /// Wait for the service to finish the copy. It may have written the
    /// destination, so a failure is a partial copy.
    async fn confirm(&self, observer: &dyn super::ServerCopyObserver) -> Result<(), ProviderError> {
        self.reader
            .poll_copy_status(&self.dest_url, &self.copy_id, observer)
            .await
            .map_err(|error| match error {
                ProviderError::Cancelled => ProviderError::Cancelled,
                other => self
                    .reader
                    .withhold_session_in(ProviderError::PartialCopy(other.to_string())),
            })
    }
}

/// The server-side copy of one blob, pending on the service.
struct BlobCopyJob {
    pending: PendingBlobCopy,
    /// The blob as a message may show it.
    name: String,
    size: u64,
}

#[async_trait]
impl super::ServerCopyJob for BlobCopyJob {
    async fn wait(
        self: Box<Self>,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        self.pending.confirm(observer).await?;
        observer.object_done(&self.name, Some(self.size));
        Ok(())
    }
}

#[async_trait]
impl StorageProvider for AzureProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Azure
    }

    fn display_name(&self) -> String {
        format!(
            "Azure:{}/{}",
            self.config.account_name, self.config.container
        )
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        // Validate config before attempting connection
        if self.config.account_name.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "Azure account name is empty".to_string(),
            ));
        }
        if self.config.container.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "Azure container name is empty".to_string(),
            ));
        }

        // Test connection by listing with max_results=1
        let endpoint = self.config.blob_endpoint();
        info!(
            "Azure connect: account='{}', container='{}', endpoint='{}'",
            self.config.account_name, self.config.container, endpoint
        );
        let url = format!(
            "{}/{}?restype=container&comp=list&maxresults=1",
            endpoint, self.config.container
        );

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

        // AZ-005: Use retry for connect test
        let resp = self
            .send_with_auth_and_retry(reqwest::Method::GET, &url, headers, 0, None)
            .await
            .map_err(|e| {
                crate::providers::keep_timeout(e, |e| {
                    ProviderError::ConnectionFailed(e.to_string())
                })
            })?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::AuthenticationFailed(format!(
                "Azure auth failed: {}",
                parse_azure_xml_error(&body)
            )));
        }

        self.connected = true;
        self.current_prefix = String::new();
        info!(
            "Connected to Azure Blob Storage: {}/{}",
            self.config.account_name, self.config.container
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        Ok(())
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let prefix = self.resolve_blob_path(path);
        // The prefix actually sent to Azure, trailing slash included. It is
        // also what makes the echoed full-path names relative, so the parser
        // gets this exact string and not `current_prefix` (which is unrelated
        // to `path` on any absolute or one-shot listing).
        let listing_prefix = if prefix.is_empty() || prefix.ends_with('/') {
            prefix.clone()
        } else {
            format!("{}/", prefix)
        };
        let prefix_param = if listing_prefix.is_empty() {
            String::new()
        } else {
            format!("&prefix={}", urlencoding::encode(&listing_prefix))
        };

        // `include=metadata` is what puts `hdi_isfolder` in the page.
        // `ResourceType` is a property and does not need it. No per-blob HEAD.
        let base_url = format!(
            "{}/{}?restype=container&comp=list&delimiter=/&include=metadata{}",
            self.config.blob_endpoint(),
            self.config.container,
            prefix_param
        );

        let items = self
            .list_blobs_paginated(&base_url, &listing_prefix)
            .await?;

        let display_prefix = if prefix.is_empty() { "/" } else { &prefix };
        Ok(items
            .into_iter()
            .map(|item| {
                let entry_path = if display_prefix == "/" {
                    format!("/{}", item.name)
                } else {
                    format!("/{}/{}", display_prefix.trim_end_matches('/'), item.name)
                };

                RemoteEntry {
                    name: item.name,
                    path: entry_path,
                    is_dir: item.is_prefix,
                    size: item.size,
                    modified: item.last_modified,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: Default::default(),
                }
            })
            .collect())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if path == ".." {
            return self.cd_up().await;
        }
        if path == "/" {
            self.current_prefix = String::new();
            return Ok(());
        }

        let new_prefix = if path.starts_with('/') {
            path.trim_start_matches('/').to_string()
        } else if self.current_prefix.is_empty() {
            path.to_string()
        } else {
            format!("{}{}/", self.current_prefix, path.trim_end_matches('/'))
        };

        // Ensure trailing slash for prefix
        self.current_prefix = if new_prefix.ends_with('/') || new_prefix.is_empty() {
            new_prefix
        } else {
            format!("{}/", new_prefix)
        };

        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        let trimmed = self.current_prefix.trim_end_matches('/');
        self.current_prefix = match trimmed.rfind('/') {
            Some(pos) => format!("{}/", &trimmed[..pos]),
            None => String::new(),
        };
        Ok(())
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        if self.current_prefix.is_empty() {
            Ok("/".to_string())
        } else {
            Ok(format!("/{}", self.current_prefix.trim_end_matches('/')))
        }
    }

    /// AZ-003: Download with progress callback support.
    /// AZ-005: Uses retry for the initial GET request.
    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        self.download_time.take(source_refused)
    }

    fn expect_moved_source(&mut self) {
        self.download_time.expect_moved();
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.download_time.begin();
        let blob_path = self.resolve_blob_path(remote_path);
        let url = self.blob_url(&blob_path);

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

        let resp = self
            .send_with_auth_and_retry(reqwest::Method::GET, &url, headers, 0, None)
            .await?;

        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Download failed: {}",
                resp.status()
            )));
        }

        // AZ-003: Get total size for progress reporting
        let total_size = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        // H-01: Streaming download: chunked writes instead of buffering entire response
        let read_time = super::multi_thread::response_time(resp.headers());
        let mut stream = resp.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        let mut bytes_received: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_http_err(|e| ProviderError::TransferFailed(e.without_url().to_string()))?;
            crate::transfer_dag::throttle::charge(
                crate::transfer_dag::governor::TransferDirection::Download,
                chunk.len() as u64,
            )
            .await;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;

            // AZ-003: Report download progress
            bytes_received += chunk.len() as u64;
            if let Some(ref cb) = progress {
                cb(bytes_received, total_size);
            }
        }
        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

        self.download_time.read(read_time);
        Ok(())
    }

    fn supports_resume(&self) -> bool {
        true
    }

    async fn begin_multipart_upload(
        &mut self,
        remote_path: &str,
        _total_size: u64,
        _content_type: Option<&str>,
        _local_source_path: Option<&str>,
    ) -> Result<MultipartHandle, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let blob_path = self.resolve_blob_path(remote_path);
        Ok(MultipartHandle {
            upload_id: uuid::Uuid::new_v4().to_string(),
            remote_path: blob_path,
        })
    }

    async fn upload_part(
        &mut self,
        handle: &MultipartHandle,
        part_number: u32,
        data: Vec<u8>,
    ) -> Result<UploadedPart, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let block_id = Self::dag_block_id(part_number)?;
        let blob_url = self.blob_url(&handle.remote_path);
        self.put_block(&blob_url, &block_id, data).await?;
        Ok(UploadedPart {
            part_number,
            etag: block_id,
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

        let mut sorted = parts;
        sorted.sort_by_key(|part| part.part_number);
        let block_ids: Vec<String> = sorted.into_iter().map(|part| part.etag).collect();
        let blob_url = self.blob_url(&handle.remote_path);
        self.put_block_list(&blob_url, &block_ids).await
    }

    async fn abort_multipart_upload(
        &mut self,
        _handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        // Azure uncommitted blocks expire automatically. There is no explicit
        // abort request for Put Block sessions.
        Ok(())
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: DAG_MULTIPART_THRESHOLD,
            multipart_part_size: DAG_MULTIPART_BLOCK_SIZE,
            // Same as the S3 arm: `--azure-upload-concurrency` reaches the DAG
            // engine through this hint only. Only an explicit setting is taken:
            // `UPLOAD_CONCURRENCY_DEFAULT` is 1 here (the legacy helper is
            // sequential), and folding that in would have cut the DAG's own
            // default fan-out from four blocks to one for everybody who sets
            // nothing.
            multipart_max_parallel: self
                .upload_concurrency_override
                .map(|n| u8::try_from(n).unwrap_or(u8::MAX))
                .unwrap_or(DAG_MULTIPART_MAX_PARALLEL),
            supports_range_download: true,
            supports_resume_download: true,
            ..Default::default()
        }
    }

    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        ProviderTransferExecutorKind::HttpClonePool
    }

    fn transfer_executor_max_sessions(&self) -> u16 {
        8
    }

    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        Ok(Box::new(self.clone()))
    }

    fn list_executor_kind(&self) -> super::ProviderListExecutorKind {
        super::ProviderListExecutorKind::HttpClonePool
    }

    fn list_executor_max_sessions(&self) -> u16 {
        8
    }

    fn clone_for_list(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        Ok(Box::new(self.clone()))
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.download_time.begin();
        let blob_path = self.resolve_blob_path(remote_path);
        let url = self.blob_url(&blob_path);

        // Where to go on from is the part on disk and its record, not the
        // offset the caller measured: see `HttpResume`.
        let this = &*self;
        let url = url.as_str();
        super::resume_http_download(
            local_path,
            remote_path,
            &super::atomic_write::ResumeSource::new(
                "azure",
                self.config
                    .endpoint
                    .as_deref()
                    .unwrap_or("https://blob.core.windows.net"),
                &self.config.account_name,
                &format!("{}/{}", self.config.container, blob_path),
            ),
            |range| async move {
                let mut headers = HeaderMap::new();
                let now = chrono::Utc::now()
                    .format("%a, %d %b %Y %H:%M:%S GMT")
                    .to_string();
                headers.insert(
                    "x-ms-date",
                    HeaderValue::from_str(&now).map_err(|e| {
                        ProviderError::Other(format!("Invalid header value: {}", e))
                    })?,
                );
                headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
                if let Some(range) = range {
                    headers.insert(
                        "Range",
                        HeaderValue::from_str(&range).map_err(|e| {
                            ProviderError::Other(format!("Invalid range header: {}", e))
                        })?,
                    );
                }
                this.send_with_auth_and_retry(reqwest::Method::GET, url, headers, 0, None)
                    .await
            },
            progress,
        )
        .await
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        let blob_path = self.resolve_blob_path(remote_path);
        let url = self.blob_url(&blob_path);

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

        // AZ-005: Use retry
        let resp = self
            .send_with_auth_and_retry(reqwest::Method::GET, &url, headers, 0, None)
            .await?;

        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Download failed: {}",
                resp.status()
            )));
        }

        // H2: Size-limited download to prevent OOM on large files
        super::response_bytes_with_limit(resp, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    /// Ranged read for remote archive/encryption surfacing (header/tail windows).
    /// Azure Blob honours the range via the signed `x-ms-range` header: because
    /// `build_canonical_headers` folds every `x-ms-*` header into the SharedKey
    /// signature, no separate signing step is needed. Falls back to a local slice
    /// if the service ever returns the whole blob (200 OK) instead of 206.
    async fn read_range(
        &mut self,
        remote_path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let blob_path = self.resolve_blob_path(remote_path);
        let url = self.blob_url(&blob_path);

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        // offset + len - 1 must not wrap: a wrapped end makes an invalid Range
        // header that servers ignore, turning a bounded probe into a full-body
        // download. (len == 0 already returned above.)
        let end = offset
            .checked_add(len - 1)
            .ok_or_else(|| ProviderError::Other("read_range end overflows u64".to_string()))?;
        headers.insert(
            "x-ms-range",
            HeaderValue::from_str(&format!("bytes={}-{}", offset, end))
                .map_err(|e| ProviderError::Other(format!("Invalid range header: {}", e)))?,
        );

        let resp = self
            .send_with_auth_and_retry(reqwest::Method::GET, &url, headers, 0, None)
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Range download failed: {}",
                status
            )));
        }
        super::ranged_read_window(resp, offset, len, "Azure range read", remote_path).await
    }

    /// AZ-001: Upload with block upload support for files >100MB.
    /// AZ-003: Reports upload progress.
    /// - Files <= 100MB: Single Put Blob (streaming)
    /// - Files > 100MB: Put Block (4MB chunks) + Put Block List
    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let blob_path = self.resolve_blob_path(remote_path);
        let url = self.blob_url(&blob_path);

        let file_meta = tokio::fs::metadata(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let file_len = file_meta.len();

        // KE-B4.4: when --azure-archive-tier-delete is active, pre-delete an
        // existing blob in Archive tier so the subsequent PUT does not fail
        // with `BlobArchived`. Best-effort: any non-Archive response (200
        // with another tier, 404, or unexpected) lets the upload proceed.
        if self.archive_tier_delete {
            if let Err(e) = self.pre_upload_archive_purge(&blob_path).await {
                warn!(
                    "azure --azure-archive-tier-delete: pre-upload purge failed for {}: {}",
                    blob_path, e
                );
            }
        }

        let upload_result = if file_len > BLOCK_UPLOAD_THRESHOLD {
            // AZ-001: Block upload for large files
            self.upload_blocks(local_path, &url, file_len, progress)
                .await
        } else {
            // Small file: single Put Blob with streaming body
            self.upload_single(local_path, &url, file_len, progress)
                .await
        };

        // KE-B4.3: post-upload `Set Blob Tier`. Best-effort: a tier failure
        // does not invalidate the upload itself, but we surface it via the
        // returned error so callers can react if they need atomic tier
        // semantics.
        if upload_result.is_ok() {
            if let Some(tier) = self.effective_access_tier().map(str::to_string) {
                if let Err(e) =
                    super::copy_stop::finish_anyway(self.set_blob_tier(&blob_path, &tier)).await
                {
                    warn!(
                        "azure --azure-access-tier {}: post-upload Set Blob Tier failed for {}: {}",
                        tier, blob_path, e
                    );
                }
            }
        }

        upload_result
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.put_marker(path, false).await
    }

    /// AZ-012: Delete with lease conflict detection.
    /// If delete fails with HTTP 412 (Precondition Failed), returns a clear error
    /// indicating a lease conflict. Full lease management (acquire/break/release)
    /// is not implemented as it is rarely needed for file manager use cases.
    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let blob_path = self.resolve_blob_path(path);
        let url = self.blob_url(&blob_path);

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

        // AZ-005: Use retry
        let resp = self
            .send_with_auth_and_retry(reqwest::Method::DELETE, &url, headers, 0, None)
            .await?;

        let status = resp.status();
        if !status.is_success() && status.as_u16() != 202 {
            // AZ-012: Detect lease conflict (HTTP 412 Precondition Failed)
            if status.as_u16() == 412 {
                return Err(ProviderError::Other(
                    "Delete failed: blob has an active lease. Break or release the lease first."
                        .to_string(),
                ));
            }
            return Err(ProviderError::Other(format!("Delete failed: {}", status)));
        }

        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: this used to be `rmdir_recursive`. A
        // directory that lists anything is refused; only its markers go: the
        // `<path>/` marker blob and the `hdi_isfolder` stub, the latter with
        // the ETag of the HEAD that saw the flag (`If-Match`).
        if path.trim_matches('/').is_empty() {
            return Err(ProviderError::InvalidPath(
                "Refusing to remove the root '/'.".into(),
            ));
        }
        self.refuse_non_empty_dir(path).await?;
        self.delete_directory_markers(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        if path.trim_matches('/').is_empty() {
            return Err(ProviderError::InvalidPath(
                "Refusing to recursively delete root '/'. This would erase the entire container."
                    .into(),
            ));
        }
        // Blob names are literal, request URLs are not: a child named `..`
        // (the prefix `x/../`) holds blobs whose delete URL resolves above
        // the folder. Every entry must be inside it before any is deleted.
        let entries = crate::sync_core::listing_to_remove(path, self.list(path).await?)?;
        for entry in entries {
            if entry.is_walkable_dir() {
                Box::pin(self.rmdir_recursive(&entry.path)).await?;
            } else {
                self.delete(&entry.path).await?;
            }
        }

        self.delete_directory_markers(path).await
    }

    /// AZ-016: Rename via Copy + Delete with async copy polling: see
    /// `copy_then_delete`.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.copy_then_delete(from, to, false).await
    }

    /// Copy Blob puts the new blob over the old one in one step, so a
    /// replace is the rename without its destination condition.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.copy_then_delete(from, to, true).await
    }

    /// AZ-007: Extracts Content-Type from HEAD response to populate mime_type.
    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let blob_path = self.resolve_blob_path(path);
        let url = self.blob_url(&blob_path);

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

        // AZ-005: Use retry
        let resp = self
            .send_with_auth_and_retry(reqwest::Method::HEAD, &url, headers, 0, None)
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            // Only a genuine absence (404/410) is NotFound. The prior blanket
            // mapping turned a 403/500/503 on an EXISTING blob into a false
            // "not found", so `exists()` would wrongly report Ok(false) and a
            // real auth/server fault would be silently swallowed.
            if status.as_u16() == 404 || status.as_u16() == 410 {
                return Err(ProviderError::NotFound(path.to_string()));
            }
            return Err(ProviderError::ServerError(format!(
                "Azure stat failed ({}): {}",
                status, path
            )));
        }

        let size = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let modified = resp
            .headers()
            .get("Last-Modified")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        // AZ-007: Extract Content-Type for mime_type
        let mime_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());

        // Hierarchical-namespace accounts answer HEAD 200 for a directory and
        // name its kind in `x-ms-resource-type`, which is asked first: a
        // directory the service made itself carries no metadata. Then the
        // `hdi_isfolder` metadata, which those accounts and the stubs AzCopy
        // and ADLS migrations leave on a flat account carry. A flat account
        // sends neither for a blob, so it stays a file.
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
        };
        // A path asked for with its trailing slash is the folder marker
        // `mkdir` writes, never a file.
        let is_dir = match header("x-ms-resource-type") {
            _ if path.ends_with('/') => true,
            Some(kind) => kind.eq_ignore_ascii_case("directory"),
            None => {
                header("x-ms-meta-hdi_isfolder").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            }
        };
        // Kept for a later request that must act on this very blob and no
        // other: the directory-stub delete sends it back in `If-Match`.
        let mut metadata = std::collections::HashMap::new();
        if let Some(etag) = header("etag") {
            metadata.insert("etag".to_string(), etag.to_string());
        }

        Ok(RemoteEntry {
            name,
            path: format!("/{}", blob_path),
            is_dir,
            size,
            modified,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type,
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

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        let entry = self.stat(path).await?;
        Ok(entry.size)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!(
            "Azure Blob Storage: {}/{}",
            self.config.account_name, self.config.container
        ))
    }

    fn session_values(&self) -> Option<Vec<String>> {
        Some(self.session_secrets())
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real Copy Blob implementation lives on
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
        match self.start_server_side_copy(from, to, observer).await? {
            Some(job) => job.wait(observer).await,
            None => Ok(()),
        }
    }

    /// A blob is one Copy Blob; a folder is every blob under it, one Copy
    /// Blob each, counted and stoppable between blobs. A folder used to get
    /// one Copy Blob on its own name, which has no blob behind it. A blob the
    /// service leaves pending is the job left to wait for; inside a folder it
    /// is awaited before the next one.
    async fn start_server_side_copy(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<Option<Box<dyn super::ServerCopyJob>>, ProviderError> {
        match self.stat(from).await {
            Ok(entry) if !entry.is_dir => {
                observer.planned(1, Some(entry.size));
                super::server_copy_progress::stop_before_write(observer)?;
                let name = self.withhold_session(from.trim_start_matches('/'));
                let started = self.start_copy_blob(from, to, false).await;
                if let Some(pending) = started.map_err(|e| self.withhold_session_in(e))? {
                    return Ok(Some(Box::new(BlobCopyJob {
                        pending,
                        name,
                        size: entry.size,
                    })));
                }
                observer.object_done(&name, Some(entry.size));
                Ok(None)
            }
            Ok(_) | Err(ProviderError::NotFound(_)) => {
                self.copy_folder_blobs(from, to, observer).await?;
                Ok(None)
            }
            Err(error) => {
                // A folder, or what cannot be told from one, is not sent file
                // by file by the text of this error; a file is as it was. Any
                // other error is answered at once, with no listing.
                let error = if crate::copy_fallback::should_attempt_copy_fallback(&error) {
                    let blob = self.resolve_blob_path(from);
                    match self.is_a_folder(blob.trim_end_matches('/')).await {
                        Ok(false) => error,
                        _ => folder_read_error(from, error),
                    }
                } else {
                    error
                };
                Err(self.withhold_session_in(error))
            }
        }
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
        let blob_path = path.trim_start_matches('/');
        let expiry_secs = options.expires_in_secs.unwrap_or(7 * 24 * 3600); // default 7 days
        let now = chrono::Utc::now();
        let start = (now - chrono::Duration::minutes(5))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let expiry = (now + chrono::Duration::seconds(expiry_secs as i64))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();

        // Service SAS for a specific blob
        let signed_permissions = "r"; // read only
        let signed_start = &start;
        let signed_expiry = &expiry;
        let canonicalized_resource = format!(
            "/blob/{}/{}/{}",
            self.config.account_name, self.config.container, blob_path
        );
        let signed_version = API_VERSION;
        let signed_protocol = "https";

        // StringToSign for Service SAS (Blob), API version 2024-11-04. The field
        // order after canonicalizedResource is fixed by the Azure Service SAS
        // spec: signedIdentifier, signedIP, signedProtocol, signedVersion,
        // signedResource, signedSnapshotTime, signedEncryptionScope, then the
        // five response-header overrides (rscc/rscd/rsce/rscl/rsct). We set
        // signedResource = "b" and leave the rest empty; the emitted token below
        // MUST declare exactly the same set (sp, st, se, spr, sv, sr=b, no sip,
        // no si), or the server recomputes a different HMAC and returns 403.
        let string_to_sign = format!(
            "{}\n{}\n{}\n{}\n\n\n{}\n{}\nb\n\n\n\n\n\n\n",
            signed_permissions,
            signed_start,
            signed_expiry,
            canonicalized_resource,
            signed_protocol,
            signed_version,
        );

        let key_bytes = BASE64
            .decode(self.config.access_key.expose_secret())
            .map_err(|e| ProviderError::Other(format!("Invalid access key: {}", e)))?;

        let mut mac = HmacSha256::new_from_slice(&key_bytes)
            .map_err(|e| ProviderError::Other(format!("HMAC error: {}", e)))?;
        mac.update(string_to_sign.as_bytes());
        let signature = BASE64.encode(mac.finalize().into_bytes());

        let sas_token = format!(
            "sp={}&st={}&se={}&spr={}&sv={}&sr=b&sig={}",
            signed_permissions,
            urlencoding::encode(signed_start),
            urlencoding::encode(signed_expiry),
            signed_protocol,
            signed_version,
            urlencoding::encode(&signature),
        );

        let blob_url = self.blob_url(blob_path);
        let share_url = format!("{}?{}", blob_url, sas_token);

        info!("Created SAS share link for {} (expires: {})", path, expiry);
        Ok(ShareLinkResult {
            url: share_url,
            password: None,
            expires_at: Some(expiry),
        })
    }
}

/// Private upload helper methods (outside trait impl to avoid async_trait limitations)
impl AzureProvider {
    /// Single Put Blob upload for files <= BLOCK_UPLOAD_THRESHOLD.
    /// AZ-003: the body reports the bytes as they go out; 100 percent waits
    /// for Azure's answer (see `UploadProgress`).
    async fn upload_single(
        &self,
        local_path: &str,
        url: &str,
        file_len: u64,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let progress = super::upload_progress::UploadProgress::new(progress, file_len);
        progress.start();
        let sas = self.config.sas_token.is_some();
        let client = self.client.clone();
        // The stream is not a byte body, so send_with_auth_and_retry cannot
        // carry it. The executor no longer restarts the upload either. The
        // file is opened once. Each attempt streams that cursor, stamps a
        // fresh x-ms-date, and signs that attempt. A connection refusal
        // before send, and an HTTP 429, are retried.
        let file = tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let cursor = super::upload_cursor::SharedUploadCursor::from_tokio(file).await;
        let reporter = &progress;
        let resp = super::http_retry::send_rebuilt_async(
            || {
                let cursor = cursor.clone();
                let client = client.clone();
                async move {
                    let mut headers = HeaderMap::new();
                    let now = chrono::Utc::now()
                        .format("%a, %d %b %Y %H:%M:%S GMT")
                        .to_string();
                    headers.insert(
                        "x-ms-date",
                        HeaderValue::from_str(&now).map_err(|e| {
                            ProviderError::Other(format!("Invalid header value: {e}"))
                        })?,
                    );
                    headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
                    headers.insert("x-ms-blob-type", HeaderValue::from_static("BlockBlob"));
                    headers.insert(CONTENT_LENGTH, HeaderValue::from(file_len));
                    let signed = self.sign_request("PUT", url, &headers, file_len)?;
                    let body = cursor
                        .attempt_body(reporter, file_len)
                        .await
                        .map_err(ProviderError::IoError)?;
                    let builder = if sas {
                        client.put(&signed).headers(headers).body(body)
                    } else {
                        headers.insert(
                            "Authorization",
                            HeaderValue::from_str(&signed).map_err(|e| {
                                ProviderError::Other(format!("Invalid header value: {e}"))
                            })?,
                        );
                        client.put(url).headers(headers).body(body)
                    };
                    Ok(builder)
                }
            },
            &azure_retry_config(),
            |error| {
                super::http_send_error(error, |error| {
                    ProviderError::NetworkError(error.without_url().to_string())
                })
            },
            true,
        )
        .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let retry_header = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format_azure_error(
                "Upload failed",
                status,
                &body,
                retry_header.as_deref(),
            )));
        }

        progress.complete();

        Ok(())
    }

    /// AZ-001: Block upload for files > BLOCK_UPLOAD_THRESHOLD.
    /// Splits file into 4MB blocks, uploads each with Put Block, then commits with Put Block List.
    /// AZ-003: Reports progress after each block.
    ///
    /// KE-B4.1: Block uploads can be parallelised through
    /// `set_upload_concurrency`. With the default `concurrency=1` the
    /// historical strictly-sequential path is preserved. When the user
    /// raises the knob, each batch of `concurrency` blocks is pre-read
    /// from disk and dispatched as parallel `Put Block` requests via
    /// `tokio::task::JoinSet`. The block list is reassembled in
    /// monotonic index order so `Put Block List` sees the expected
    /// sequence regardless of completion order.
    async fn upload_blocks(
        &self,
        local_path: &str,
        blob_url: &str,
        file_len: u64,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        // Each acknowledged block moves the bar; 100 percent waits for Put
        // Block List (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(progress, file_len);
        let concurrency = self.effective_upload_concurrency().max(1);
        let source = super::upload_source::UploadSource::observe(local_path).await?;
        let mut file = tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        let mut block_ids: Vec<String> = Vec::new();
        let mut bytes_uploaded: u64 = 0;
        let mut block_index: u32 = 0;

        loop {
            // Pre-read up to `concurrency` blocks from disk before
            // dispatching them. Each batch entry is (index, id, payload).
            let mut batch: Vec<(u32, String, Vec<u8>)> = Vec::with_capacity(concurrency);
            for _ in 0..concurrency {
                let mut buf = vec![0u8; BLOCK_SIZE];
                let mut filled = 0;

                while filled < BLOCK_SIZE {
                    let n = file.read(&mut buf[filled..]).await.map_err(|e| {
                        ProviderError::TransferFailed(format!("File read error: {}", e))
                    })?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }

                if filled == 0 {
                    break;
                }
                buf.truncate(filled);

                // Zero-padded 6-digit base64 keeps every block ID the same
                // length, a hard Azure requirement for Put Block List.
                let block_id_raw = format!("{:06}", block_index);
                let block_id = BASE64.encode(block_id_raw.as_bytes());
                batch.push((block_index, block_id, buf));
                block_index += 1;
            }

            if batch.is_empty() {
                break;
            }

            if concurrency == 1 {
                // Fast path: a single block, send inline so we don't pay
                // the JoinSet bookkeeping cost on legacy serial uploads.
                let (idx, id, data) = batch.into_iter().next().expect("batch non-empty");
                let data_len = data.len() as u64;
                self.put_block(blob_url, &id, data).await?;
                let _ = idx; // index is implicit in append order on serial path
                block_ids.push(id);
                bytes_uploaded += data_len;
                progress.report(bytes_uploaded);
            } else {
                let mut joinset = tokio::task::JoinSet::new();
                for (idx, id, data) in batch.into_iter() {
                    let provider = self.clone();
                    let url = blob_url.to_string();
                    let id_owned = id.clone();
                    let data_len = data.len() as u64;
                    joinset.spawn(super::copy_stop::carried(async move {
                        provider.put_block(&url, &id_owned, data).await?;
                        Ok::<(u32, String, u64), ProviderError>((idx, id_owned, data_len))
                    }));
                }
                // Collect results, reassemble in monotonic index order.
                let mut completed: Vec<(u32, String, u64)> = Vec::new();
                while let Some(joined) = joinset.join_next().await {
                    match joined {
                        Ok(Ok(tuple)) => completed.push(tuple),
                        Ok(Err(e)) => {
                            joinset.abort_all();
                            while joinset.join_next().await.is_some() {}
                            return Err(e);
                        }
                        Err(e) => {
                            joinset.abort_all();
                            while joinset.join_next().await.is_some() {}
                            return Err(ProviderError::TransferFailed(format!(
                                "Block upload task panicked: {e}"
                            )));
                        }
                    }
                }
                completed.sort_by_key(|(idx, _, _)| *idx);
                for (_, id, data_len) in completed.into_iter() {
                    block_ids.push(id);
                    bytes_uploaded += data_len;
                    progress.report(bytes_uploaded);
                }
            }
        }

        if block_ids.is_empty() {
            return Err(ProviderError::TransferFailed(
                "No data read from file".to_string(),
            ));
        }

        // The blocks were read from one version of the file, or the commit
        // would publish a mixture; uncommitted blocks expire on their own.
        source.ensure_unchanged("Azure block upload").await?;

        // Commit all blocks
        self.put_block_list(blob_url, &block_ids).await?;

        // AZ-003: the blocks are committed
        progress.complete();

        debug!(
            "Block upload complete: {} blocks, {} bytes",
            block_ids.len(),
            file_len
        );
        Ok(())
    }

    // =========================================================================
    // Azure Enterprise Features (Blob Tier, Soft Delete)
    // =========================================================================

    /// KE-B4.4: HEAD the target blob; if it exists in `Archive` access
    /// tier, DELETE it so a subsequent PUT does not fail with
    /// `BlobArchived`. Returns `Ok(())` on success (blob purged) or when
    /// no purge was needed (blob missing, or not in Archive tier).
    /// Network or auth errors are propagated; the upload caller logs them
    /// at WARN and proceeds anyway because the eventual PUT will surface
    /// any real failure.
    async fn pre_upload_archive_purge(&self, blob_path: &str) -> Result<(), ProviderError> {
        let url = self.blob_url(blob_path);
        let mut head_headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        head_headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        head_headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

        let resp = self
            .send_with_auth_and_retry(reqwest::Method::HEAD, &url, head_headers, 0, None)
            .await?;

        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(());
        }
        if !status.is_success() {
            // Don't propagate non-404 HEAD failures: the upload PUT will
            // hit the same auth path and surface a more useful error.
            debug!(
                "azure pre_upload_archive_purge: HEAD {} returned {}; skipping",
                blob_path, status
            );
            return Ok(());
        }

        let tier = resp
            .headers()
            .get("x-ms-access-tier")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if tier != "archive" {
            return Ok(());
        }

        // Existing blob is Archive: delete it so the PUT succeeds.
        let mut del_headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        del_headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        del_headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        let del = self
            .send_with_auth_and_retry(reqwest::Method::DELETE, &url, del_headers, 0, None)
            .await?;
        if del.status().is_success() || del.status().as_u16() == 202 {
            info!(
                "azure --azure-archive-tier-delete: purged Archive blob {}",
                blob_path
            );
            Ok(())
        } else {
            let s = del.status();
            let body = del.text().await.unwrap_or_default();
            Err(ProviderError::Other(format!(
                "Archive purge DELETE failed ({}): {}",
                s,
                parse_azure_xml_error(&body)
            )))
        }
    }

    /// Set the access tier of a blob (Hot, Cool, Cold, Archive).
    /// For rehydration from Archive, set tier to Hot or Cool.
    pub async fn set_blob_tier(&self, blob_path: &str, tier: &str) -> Result<(), ProviderError> {
        if !AZURE_ACCESS_TIERS.contains(&tier) {
            return Err(ProviderError::InvalidConfig(format!(
                "Not an access tier: {tier}"
            )));
        }
        let resolved = self.resolve_blob_path(blob_path);
        let url = format!("{}?comp=tier", self.blob_url(&resolved));

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        headers.insert(
            "x-ms-access-tier",
            tier.parse()
                .map_err(|_| ProviderError::InvalidConfig(format!("Invalid tier: {}", tier)))?,
        );

        let response = self
            .send_with_auth_and_retry(reqwest::Method::PUT, &url, headers, 0, None)
            .await?;

        match response.status() {
            reqwest::StatusCode::OK | reqwest::StatusCode::ACCEPTED => {
                tracing::info!("Set blob tier '{}' -> {}", resolved, tier);
                Ok(())
            }
            status => {
                let body = response.text().await.unwrap_or_default();
                Err(ProviderError::ServerError(format!(
                    "Set blob tier failed ({}): {}",
                    status,
                    parse_azure_xml_error(&body)
                )))
            }
        }
    }

    /// List soft-deleted blobs in the container.
    pub async fn list_deleted_blobs(&self) -> Result<Vec<super::RemoteEntry>, ProviderError> {
        let base_url = format!(
            "{}?restype=container&comp=list&include=deleted",
            self.blob_url("")
        );

        let mut all_entries = Vec::new();
        let mut marker: Option<String> = None;

        loop {
            let url = match &marker {
                Some(m) => format!("{}&marker={}", base_url, urlencoding::encode(m)),
                None => base_url.clone(),
            };

            let mut headers = HeaderMap::new();
            let now = chrono::Utc::now()
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string();
            headers.insert(
                "x-ms-date",
                HeaderValue::from_str(&now)
                    .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
            );
            headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

            let response = self
                .send_with_auth_and_retry(reqwest::Method::GET, &url, headers, 0, None)
                .await?;

            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                return Err(ProviderError::ServerError(format!(
                    "List deleted blobs failed ({}): {}",
                    status,
                    parse_azure_xml_error(&body)
                )));
            }

            let body = response
                .text()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.without_url().to_string()))?;

            let mut next_marker: Option<String> = None;
            let mut reader = quick_xml::Reader::from_str(&body);
            // No trim_text: blob-name fragments around XML entities must
            // survive intact (entity-adjacent spaces are part of the name).
            reader.config_mut().trim_text(false);
            let mut buf = Vec::new();
            let mut in_blob = false;
            let mut blob_name = String::new();
            let mut blob_size = String::new();
            let mut blob_modified: Option<String> = None;
            let mut deleted = String::new();
            let mut tag_name = String::new();
            let mut completeness = ListingCompleteness::default();

            loop {
                let event = reader.read_event_into(&mut buf);
                completeness.see(&event)?;
                match event {
                    Ok(quick_xml::events::Event::Start(ref e)) => {
                        let name = e.name().as_ref().to_string();
                        if name == "Blob" {
                            in_blob = true;
                            blob_name.clear();
                            blob_size.clear();
                            blob_modified = None;
                            deleted.clear();
                        }
                        // Read from its own element only, whatever came before.
                        match name.as_str() {
                            "Content-Length" => blob_size.clear(),
                            "Deleted" => deleted.clear(),
                            _ => {}
                        }
                        tag_name = name;
                    }
                    Ok(quick_xml::events::Event::Text(ref e)) => {
                        let text = e.as_ref().to_string();
                        // Skip indentation-only fragments, but preserve
                        // whitespace inside <Name>: there it is payload
                        // (e.g. `a&amp; &amp;b.txt`).
                        if text.trim().is_empty() && !(in_blob && tag_name == "Name") {
                            buf.clear();
                            continue;
                        }
                        if in_blob {
                            match tag_name.as_str() {
                                "Name" => blob_name.push_str(&text),
                                "Deleted" => deleted.push_str(&text),
                                "Content-Length" => blob_size.push_str(&text),
                                "Last-Modified" => {
                                    blob_modified
                                        .get_or_insert_with(String::new)
                                        .push_str(&text);
                                }
                                _ => {}
                            }
                        } else if tag_name == "NextMarker" {
                            next_marker.get_or_insert_with(String::new).push_str(&text);
                        }
                    }
                    Ok(quick_xml::events::Event::GeneralRef(ref e)) => {
                        if let Some(ch) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                            if in_blob {
                                match tag_name.as_str() {
                                    "Name" => blob_name.push_str(&ch),
                                    "Deleted" => deleted.push_str(&ch),
                                    "Content-Length" => blob_size.push_str(&ch),
                                    "Last-Modified" => {
                                        blob_modified.get_or_insert_with(String::new).push_str(&ch);
                                    }
                                    _ => {}
                                }
                            } else if tag_name == "NextMarker" {
                                next_marker.get_or_insert_with(String::new).push_str(&ch);
                            }
                        }
                    }
                    Ok(quick_xml::events::Event::End(ref e)) if e.name().as_ref() == "Blob" => {
                        if in_blob && deleted.trim() == "true" && !blob_name.is_empty() {
                            let mut meta = std::collections::HashMap::new();
                            meta.insert("deleted".to_string(), "true".to_string());
                            all_entries.push(super::RemoteEntry {
                                name: blob_name
                                    .rsplit('/')
                                    .next()
                                    .unwrap_or(&blob_name)
                                    .to_string(),
                                path: blob_name.clone(),
                                is_dir: false,
                                size: blob_size.trim().parse().unwrap_or(0),
                                modified: blob_modified.as_ref().map(|m| m.trim().to_string()),
                                permissions: None,
                                owner: None,
                                group: None,
                                is_symlink: false,
                                link_target: None,
                                mime_type: None,
                                metadata: meta,
                            });
                        }
                        in_blob = false;
                    }
                    Ok(quick_xml::events::Event::Eof) => break,
                    _ => {}
                }
                buf.clear();
            }

            if next_marker.is_some() {
                marker = next_marker.map(|m| m.trim().to_string());
            } else {
                break;
            }
        }

        Ok(all_entries)
    }

    /// Undelete a soft-deleted blob.
    pub async fn undelete_blob(&self, blob_path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_blob_path(blob_path);
        let url = format!("{}?comp=undelete", self.blob_url(&resolved));

        let mut headers = HeaderMap::new();
        let now = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_str(&now)
                .map_err(|e| ProviderError::Other(format!("Invalid header value: {}", e)))?,
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));

        let response = self
            .send_with_auth_and_retry(reqwest::Method::PUT, &url, headers, 0, None)
            .await?;

        match response.status() {
            reqwest::StatusCode::OK => {
                tracing::info!("Undeleted blob '{}'", resolved);
                Ok(())
            }
            status => {
                let body = response.text().await.unwrap_or_default();
                Err(ProviderError::ServerError(format!(
                    "Undelete blob failed ({}): {}",
                    status,
                    parse_azure_xml_error(&body)
                )))
            }
        }
    }
}

/// Whether a `comp=list` answer names at least one blob or prefix.
fn lists_a_blob(xml: &str) -> bool {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e))
                if matches!(e.name().as_ref(), "Blob" | "BlobPrefix") =>
            {
                return true
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
        buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = AzureProvider::new(test_config());
        provider.current_prefix = "opened/".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Azure,
            "opened/",
            |path| provider.resolve_blob_path(path),
        );
    }

    /// A file rewritten while its blocks are read is not committed: the first
    /// block reaches the server, the file is rewritten at the same size, and
    /// `Put Block List` must never arrive (before the check it did, and the
    /// blob was a mixture of the two versions).
    #[tokio::test]
    async fn a_file_rewritten_during_a_block_upload_is_not_committed() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("big.bin");
        let size = BLOCK_SIZE + 10;
        std::fs::write(&local, vec![b'A'; size]).unwrap();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let rewrite = local.clone();
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let log = Arc::clone(&log);
                let rewrite = rewrite.clone();
                async move {
                    let query = req.uri().query().unwrap_or("").to_string();
                    let _ = axum::body::to_bytes(req.into_body(), usize::MAX).await;
                    let first = {
                        let mut log = log.lock().unwrap();
                        log.push(query);
                        log.len() == 1
                    };
                    if first {
                        let modified = std::fs::metadata(&rewrite).unwrap().modified().unwrap();
                        std::fs::write(&rewrite, vec![b'B'; size]).unwrap();
                        std::fs::File::options()
                            .write(true)
                            .open(&rewrite)
                            .unwrap()
                            .set_modified(modified + std::time::Duration::from_secs(5))
                            .unwrap();
                    }
                    axum::response::Response::builder()
                        .status(201)
                        .body(axum::body::Body::empty())
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let url = provider.blob_url("big.bin");

        let err = provider
            .upload_blocks(local.to_str().unwrap(), &url, size as u64, None)
            .await
            .expect_err("a rewritten source must not be committed");
        assert!(
            err.to_string()
                .contains(super::super::upload_source::UPLOAD_SOURCE_CHANGED_MARKER),
            "{err}"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "both blocks are sent: {seen:?}");
        assert!(
            seen.iter().all(|q| q.starts_with("comp=block&")),
            "Put Block List must not be sent: {seen:?}"
        );
    }

    fn test_config() -> AzureConfig {
        AzureConfig {
            account_name: "myacc".to_string(),
            access_key: secrecy::SecretString::from("dGVzdGtleQ==".to_string()),
            container: "mycontainer".to_string(),
            sas_token: None,
            endpoint: None,
        }
    }

    /// A window the connection drops is resumed from its mark: a body cut
    /// halfway was a `TransferFailed` from the capped reader, which failed
    /// the download.
    #[tokio::test]
    async fn a_window_the_connection_drops_is_recoverable() {
        super::super::multi_thread::window_server::assert_a_dropped_window_is_recoverable(|addr| {
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            Box::new(provider)
        })
        .await;
    }

    /// A range read the service answers with the whole blob (the range
    /// ignored) is read only up to the window's end: it was read whole, up to
    /// the in-memory cap, before the window was cut out of it.
    #[tokio::test]
    async fn a_range_ignored_answer_reads_only_the_window() {
        super::super::multi_thread::window_server::assert_a_range_ignored_answer_reads_only_the_window(
            |addr| {
                let mut config = test_config();
                config.endpoint = Some(format!("http://{addr}"));
                let mut provider = AzureProvider::new(config);
                provider.connected = true;
                Box::new(provider)
            },
        )
        .await;
    }

    /// D7 on Azure: a blob service that accepts the connection and never
    /// answers made the connect test a `ConnectionFailed`, because the connect
    /// filed every failure of its request as one. It is a timeout.
    #[tokio::test]
    async fn a_connect_the_service_never_answers_is_a_timeout() {
        let mut config = test_config();
        config.endpoint = Some(
            crate::providers::mute_http_endpoint()
                .trim_end_matches('/')
                .to_string(),
        );
        let mut provider = AzureProvider::new(config);
        provider.client = reqwest::Client::builder()
            .read_timeout(std::time::Duration::from_millis(300))
            .build()
            .unwrap();
        let outcome = provider.connect().await;
        assert!(
            matches!(outcome, Err(ProviderError::Timeout)),
            "{outcome:?}"
        );
    }

    /// A blob service double for container `mycontainer` holding `existing`
    /// (blob names). A listing names the first blob under its prefix; under
    /// `e/` the first page is empty with a continuation marker. A Copy
    /// Blob onto an existing blob under `If-None-Match: *` answers 412, as
    /// Azure does; any other copy lands and completes at once; a delete
    /// succeeds. Returns a provider pointed at it and every request as
    /// `METHOD path if-none-match`.
    async fn provider_on_blob_service(
        existing: &'static [&'static str],
    ) -> (AzureProvider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::{Arc, Mutex};
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&log);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let condition = req
                        .headers()
                        .get("if-none-match")
                        .map(|v| v.to_str().unwrap().to_string())
                        .unwrap_or_default();
                    seen.lock()
                        .unwrap()
                        .push(format!("{} {path} {condition}", req.method()));
                    let blob = path.trim_start_matches("/mycontainer/");
                    if req.method() == axum::http::Method::GET && path == "/mycontainer" {
                        let query = urlencoding::decode(req.uri().query().unwrap_or(""))
                            .unwrap()
                            .to_string();
                        let prefix = query
                            .split('&')
                            .find_map(|pair| pair.strip_prefix("prefix="))
                            .unwrap_or("");
                        // Under `e/` the first page is empty and says to go on.
                        if prefix == "e/" && !query.contains("marker=M1") {
                            return axum::response::Response::builder()
                                .status(200)
                                .body(axum::body::Body::from(
                                    "<EnumerationResults><Blobs /><NextMarker>M1</NextMarker></EnumerationResults>",
                                ))
                                .unwrap();
                        }
                        let blobs: String = existing
                            .iter()
                            .filter(|name| name.starts_with(prefix))
                            .take(1)
                            .map(|name| format!("<Blob><Name>{name}</Name></Blob>"))
                            .collect();
                        return axum::response::Response::builder()
                            .status(200)
                            .body(axum::body::Body::from(format!(
                                "<EnumerationResults><Blobs>{blobs}</Blobs></EnumerationResults>"
                            )))
                            .unwrap();
                    }
                    // A copy from a name that is only a folder prefix finds
                    // no blob, as on Azure.
                    let copy_source = req
                        .headers()
                        .get("x-ms-copy-source")
                        .map(|v| v.to_str().unwrap().to_string())
                        .unwrap_or_default();
                    let source = copy_source
                        .rsplit_once("/mycontainer/")
                        .map(|(_, name)| name.to_string())
                        .unwrap_or_default();
                    let source_is_a_folder = !source.is_empty()
                        && !existing.contains(&source.as_str())
                        && existing.iter().any(|name| name.starts_with(&format!("{source}/")));
                    let status = match req.method().as_str() {
                        "PUT" if source_is_a_folder => 404,
                        "PUT" if condition == "*" && existing.contains(&blob) => 412,
                        "PUT" | "DELETE" => 202,
                        _ => 404,
                    };
                    axum::response::Response::builder()
                        .status(status)
                        .header("x-ms-copy-status", "success")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        (provider, log)
    }

    #[tokio::test]
    async fn a_download_keeps_the_time_of_its_response_for_a_caller_that_saw_a_refusal() {
        const SERVED: &str = "Wed, 21 Oct 2026 07:28:00 GMT";
        let app = axum::Router::new().fallback(axum::routing::any(|| async {
            axum::response::Response::builder()
                .header("last-modified", SERVED)
                .body(axum::body::Body::from(vec![7u8; 16]))
                .unwrap()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.bin");
        provider
            .download("/x.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(provider.take_download_time(false), None, "a plain download");
        assert_eq!(provider.take_download_time(true).as_deref(), Some(SERVED));
    }

    /// A blob service double for container `mycontainer` that answers the
    /// listing of each prefix in `listings` with the blob names and the
    /// `BlobPrefix` names given for it (a name ending in `/` is a prefix);
    /// any other prefix lists empty and any blob HEAD is a 404. Returns a
    /// provider pointed at it and every DELETE path as it reached the server.
    async fn provider_on_prefix_listings(
        listings: &'static [(&'static str, &'static [&'static str])],
    ) -> (AzureProvider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::{Arc, Mutex};
        let deletes: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&deletes);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let reply = |status: u16, body: String| {
                        axum::response::Response::builder()
                            .status(status)
                            .body(axum::body::Body::from(body))
                            .unwrap()
                    };
                    match req.method().as_str() {
                        "GET" if path == "/mycontainer" => {
                            let query = urlencoding::decode(req.uri().query().unwrap_or(""))
                                .unwrap()
                                .to_string();
                            let prefix = query
                                .split('&')
                                .find_map(|pair| pair.strip_prefix("prefix="))
                                .unwrap_or("");
                            let names = listings
                                .iter()
                                .find(|(listed, _)| *listed == prefix)
                                .map_or(&[][..], |(_, names)| *names);
                            let blobs: String = names
                                .iter()
                                .map(|name| {
                                    if name.ends_with('/') {
                                        format!("<BlobPrefix><Name>{name}</Name></BlobPrefix>")
                                    } else {
                                        format!("<Blob><Name>{name}</Name></Blob>")
                                    }
                                })
                                .collect();
                            reply(
                                200,
                                format!(
                                    "<EnumerationResults><Blobs>{blobs}</Blobs></EnumerationResults>"
                                ),
                            )
                        }
                        "DELETE" => {
                            seen.lock().unwrap().push(path);
                            reply(202, String::new())
                        }
                        _ => reply(404, String::new()),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        (provider, deletes)
    }

    /// Every PUT a copy double received: (path, `x-ms-copy-source`).
    type CopyLog = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

    /// [`provider_on_prefix_listings`] for copies: every PUT is recorded as
    /// (path, `x-ms-copy-source`) and answers 202 with the copy done; a
    /// blob HEAD is a 404, so a folder path has no blob of its own.
    async fn provider_on_copy_listings(
        listings: &'static [(&'static str, &'static [&'static str])],
    ) -> (AzureProvider, CopyLog) {
        provider_on_copy_storage(listings, &[], None).await
    }

    /// [`provider_on_copy_listings`] where a HEAD of a blob path in
    /// `existing` answers 200, a copy whose source holds `failing` answers
    /// 500, and the provider signs with `sas` when given.
    async fn provider_on_copy_storage(
        listings: &'static [(&'static str, &'static [&'static str])],
        existing: &'static [&'static str],
        sas: Option<&'static str>,
    ) -> (AzureProvider, CopyLog) {
        let failing = "FAILS";
        use std::sync::Arc;
        let puts: CopyLog = Arc::default();
        let seen = Arc::clone(&puts);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let reply = |status: u16, body: String| {
                        axum::response::Response::builder()
                            .status(status)
                            .header("x-ms-copy-status", "success")
                            .body(axum::body::Body::from(body))
                            .unwrap()
                    };
                    match req.method().as_str() {
                        "GET" if path == "/mycontainer" => {
                            let query = urlencoding::decode(req.uri().query().unwrap_or(""))
                                .unwrap()
                                .to_string();
                            let prefix = query
                                .split('&')
                                .find_map(|pair| pair.strip_prefix("prefix="))
                                .unwrap_or("");
                            let names = listings
                                .iter()
                                .find(|(listed, _)| *listed == prefix)
                                .map_or(&[][..], |(_, names)| *names);
                            let blobs: String = names
                                .iter()
                                .map(|name| {
                                    if name.ends_with('/') {
                                        format!("<BlobPrefix><Name>{name}</Name></BlobPrefix>")
                                    } else {
                                        format!("<Blob><Name>{name}</Name><Properties><Content-Length>4</Content-Length></Properties></Blob>")
                                    }
                                })
                                .collect();
                            reply(
                                200,
                                format!(
                                    "<EnumerationResults><Blobs>{blobs}</Blobs></EnumerationResults>"
                                ),
                            )
                        }
                        "PUT" => {
                            let source = req
                                .headers()
                                .get("x-ms-copy-source")
                                .map(|v| v.to_str().unwrap().to_string());
                            let fails = source.as_deref().is_some_and(|s| s.contains(failing));
                            let only_if_absent = req
                                .headers()
                                .get("if-none-match")
                                .is_some_and(|v| v == "*");
                            let occupied = existing.contains(&path.as_str());
                            seen.lock().unwrap().push((path, source));
                            if only_if_absent && seen
                                .lock()
                                .unwrap()
                                .last()
                                .is_some_and(|put| put.0.contains("NOCONDITION"))
                            {
                                // A service that cannot do conditional writes,
                                // by the status and the words the name asks for.
                                let put = seen.lock().unwrap().last().unwrap().0.clone();
                                let status = match &put {
                                    put if put.contains("_400") => 400,
                                    put if put.contains("_405") => 405,
                                    _ => 501,
                                };
                                let words = if put.contains("_WORDS") {
                                    "Condition headers are not supported."
                                } else {
                                    ""
                                };
                                reply(status, words.to_string())
                            } else if only_if_absent && occupied {
                                let mut refused = reply(409, String::new());
                                refused.headers_mut().insert(
                                    "x-ms-error-code",
                                    HeaderValue::from_static("BlobAlreadyExists"),
                                );
                                refused
                            } else if fails {
                                reply(500, String::new())
                            } else {
                                reply(if source_is_copy(&seen) { 202 } else { 201 }, String::new())
                            }
                        }
                        // A blob whose name says so holds bytes.
                        "HEAD" if existing.contains(&path.as_str()) => {
                            let full = path.trim_end_matches('/').ends_with("_FULL");
                            reply(200, if full { "full" } else { "" }.to_string())
                        }
                        // The read of a blob: a copy made by the server has none.
                        "GET" => {
                            seen.lock().unwrap().push((format!("GET {path}"), None));
                            reply(404, String::new())
                        }
                        _ => reply(404, String::new()),
                    }
                }
            }));
        fn source_is_copy(seen: &CopyLog) -> bool {
            seen.lock()
                .unwrap()
                .last()
                .is_some_and(|put| put.1.is_some())
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.sas_token = sas.map(|t| secrecy::SecretString::from(t.to_string()));
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        (provider, puts)
    }

    #[derive(Default)]
    struct CopyRecorder {
        planned: std::sync::Mutex<Vec<(u64, Option<u64>)>>,
        done: std::sync::Mutex<Vec<String>>,
        stop_after: Option<usize>,
    }

    impl crate::providers::ServerCopyObserver for CopyRecorder {
        fn planned(&self, objects: u64, bytes: Option<u64>) {
            self.planned.lock().unwrap().push((objects, bytes));
        }
        fn object_done(&self, key: &str, _bytes: Option<u64>) {
            self.done.lock().unwrap().push(key.to_string());
        }
        fn should_stop(&self) -> bool {
            self.stop_after
                .is_some_and(|after| self.done.lock().unwrap().len() >= after)
        }
    }

    const FOLDER: &[(&str, &[&str])] =
        &[("d/", &["d/a.txt", "d/sub/"]), ("d/sub/", &["d/sub/b.txt"])];

    /// #1633 follow-up: a folder is copied blob by blob (one Copy Blob on the
    /// folder's own name had no blob behind it), counted, with its folders'
    /// markers so empty ones come along.
    #[tokio::test]
    async fn a_folder_copy_copies_every_blob_under_it_and_counts_them() {
        let (mut provider, puts) = provider_on_copy_listings(FOLDER).await;
        let recorder = CopyRecorder::default();
        provider
            .server_side_copy_observed("/d", "/e", &recorder)
            .await
            .expect("copy");
        let puts = puts.lock().unwrap().clone();
        let copies: Vec<(String, String)> = puts
            .iter()
            .filter_map(|(path, source)| {
                source.as_ref().map(|s| {
                    (
                        path.clone(),
                        s.rsplit_once("/mycontainer/").unwrap().1.to_string(),
                    )
                })
            })
            .collect();
        assert_eq!(
            copies,
            vec![
                ("/mycontainer/e/a.txt".to_string(), "d/a.txt".to_string()),
                (
                    "/mycontainer/e/sub/b.txt".to_string(),
                    "d/sub/b.txt".to_string()
                ),
            ]
        );
        let markers: Vec<&String> = puts
            .iter()
            .filter(|p| p.1.is_none())
            .map(|p| &p.0)
            .collect();
        assert_eq!(markers, vec!["/mycontainer/e/", "/mycontainer/e/sub/"]);
        // The two markers are objects the copy writes, counted first.
        assert_eq!(recorder.planned.lock().unwrap()[0].0, 4);
        assert_eq!(
            *recorder.done.lock().unwrap(),
            vec!["/e/", "/e/sub/", "d/a.txt", "d/sub/b.txt"]
        );
    }

    /// Quick F10: a `..` child of the folder would be copied through a URL
    /// the parser rewrites; the walk refuses it before any copy.
    #[tokio::test]
    async fn a_folder_copy_refuses_a_dot_dot_child_before_copying() {
        let (mut provider, puts) =
            provider_on_copy_listings(&[("d/", &["d/a.txt", "d/../"]), ("d/../", &["d/../keep"])])
                .await;
        let outcome = provider.server_side_copy("/d", "/e").await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(puts.lock().unwrap().is_empty());
    }

    /// CodeRabbit on #1752: a folder copy onto an occupied destination (a
    /// blob, a marker, or blobs under it) is refused before any write.
    #[tokio::test]
    async fn a_folder_copy_onto_an_occupied_destination_writes_nothing() {
        for existing in [&["/mycontainer/e"][..], &["/mycontainer/e/"][..]] {
            let existing: &'static [&'static str] = Box::leak(existing.to_vec().into_boxed_slice());
            let (mut provider, puts) = provider_on_copy_storage(FOLDER, existing, None).await;
            let outcome = provider.server_side_copy("/d", "/e").await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{outcome:?}"
            );
            assert!(puts.lock().unwrap().is_empty());
        }
        let (mut provider, puts) =
            provider_on_copy_storage(&[("d/", &["d/a.txt"]), ("e/", &["e/kept.txt"])], &[], None)
                .await;
        let outcome = provider.server_side_copy("/d", "/e").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(puts.lock().unwrap().is_empty());
    }

    /// CodeRabbit on #1752: a folder that is only its `<path>/` marker is
    /// copied as an empty folder, not reported as not found.
    #[tokio::test]
    async fn a_marker_only_folder_is_copied_as_its_marker() {
        let (mut provider, puts) = provider_on_copy_storage(&[], &["/mycontainer/d/"], None).await;
        provider
            .server_side_copy("/d", "/e")
            .await
            .expect("marker copy");
        let puts = puts.lock().unwrap().clone();
        assert_eq!(puts, vec![("/mycontainer/e/".to_string(), None)]);
    }

    /// CodeRabbit on #1752: a Stop raised before the folders are created
    /// writes no marker and copies nothing.
    #[tokio::test]
    async fn a_stop_before_the_markers_writes_nothing() {
        let (mut provider, puts) = provider_on_copy_listings(FOLDER).await;
        let recorder = CopyRecorder {
            stop_after: Some(0),
            ..Default::default()
        };
        let outcome = provider
            .server_side_copy_observed("/d", "/e", &recorder)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(
            puts.lock().unwrap().is_empty(),
            "{:?}",
            puts.lock().unwrap()
        );
    }

    /// CodeRabbit on #1752: a failure after the destination changed is a
    /// partial copy, never retried another way, and the SAS token a blob
    /// name reflects is withheld from its message.
    #[tokio::test]
    async fn a_failed_folder_copy_is_partial_and_withholds_the_sas_token() {
        let (mut provider, _) = provider_on_copy_storage(
            &[("d/", &["d/a.txt", "d/sig=FAILS1234567"])],
            &[],
            Some("sig=FAILS1234567"),
        )
        .await;
        let outcome = provider.server_side_copy("/d", "/e").await;
        let Err(ProviderError::PartialCopy(message)) = outcome else {
            panic!("{outcome:?}");
        };
        // The marker and a.txt were written before the failing blob.
        assert!(message.contains("Copied 2 of 3"), "{message}");
        assert!(!message.contains("FAILS1234567"), "{message}");
        assert!(!crate::copy_fallback::should_attempt_copy_fallback(
            &ProviderError::PartialCopy(message)
        ));
    }

    /// The names told to the observer are what a message may show: a SAS
    /// signature one of them reflects is withheld, for a blob and for the
    /// markers and blobs of a folder.
    #[tokio::test]
    async fn a_copied_name_that_reflects_the_sas_signature_is_withheld() {
        for (from, done) in [
            ("/d", &["/e/", "/e/[REDACTED]/", "d/[REDACTED]/a.txt"][..]),
            ("/x/REFLECT1234", &["x/[REDACTED]"][..]),
        ] {
            let (mut provider, _) = provider_on_copy_storage(
                &[
                    ("d/", &["d/REFLECT1234/"]),
                    ("d/REFLECT1234/", &["d/REFLECT1234/a.txt"]),
                    ("x/", &["x/REFLECT1234"]),
                    ("x/REFLECT1234", &["x/REFLECT1234"]),
                ],
                &["/mycontainer/x/REFLECT1234"],
                Some("sig=REFLECT1234"),
            )
            .await;
            let recorder = CopyRecorder::default();
            provider
                .server_side_copy_observed(from, "/e", &recorder)
                .await
                .unwrap_or_else(|error| panic!("{from}: {error:?}"));
            assert_eq!(*recorder.done.lock().unwrap(), done, "{from}");
        }
    }

    /// CodeRabbit on #1752: the log of a stopped copy names the folder and the
    /// blob, which can repeat the SAS signature.
    #[tokio::test]
    async fn the_log_of_a_stopped_copy_withholds_the_sas_signature() {
        let (provider, _) = provider_on_copy_storage(&[], &[], Some("sig=REFLECT1234")).await;
        for during in [None, Some("REFLECT1234/a.txt")] {
            let line = provider.log_stopped_copy("REFLECT1234", 1, 3, during);
            assert!(line.contains("stopped after 1 of 3"), "{line}");
            assert!(!line.contains("REFLECT1234"), "{line}");
        }
    }

    /// CodeRabbit on #1752: a plain blob `d` is not the folder `d/`, so a copy
    /// of that folder finds nothing and writes nothing.
    #[tokio::test]
    async fn a_plain_blob_does_not_stand_for_a_missing_folder() {
        let (mut provider, puts) = provider_on_copy_storage(&[], &["/mycontainer/d"], None).await;
        let outcome = provider.server_side_copy("/d/", "/e").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert!(puts.lock().unwrap().is_empty());
    }

    /// CodeRabbit on #1752: a blob named `d/` that holds bytes is copied with
    /// them, for the folder itself and for one inside it.
    #[tokio::test]
    async fn a_folder_marker_that_holds_bytes_is_copied_with_them() {
        let (mut provider, puts) = provider_on_copy_storage(
            &[
                ("d_FULL/", &["d_FULL/s_FULL/", "d_FULL/plain/"]),
                ("d_FULL/s_FULL/", &["d_FULL/s_FULL/a.txt"]),
            ],
            &["/mycontainer/d_FULL/", "/mycontainer/d_FULL/s_FULL/"],
            None,
        )
        .await;
        provider.server_side_copy("/d_FULL", "/e").await.unwrap();
        let puts = puts.lock().unwrap();
        for (target, source) in [
            ("/mycontainer/e/", Some("/mycontainer/d_FULL/")),
            (
                "/mycontainer/e/s_FULL/",
                Some("/mycontainer/d_FULL/s_FULL/"),
            ),
            ("/mycontainer/e/plain/", None),
        ] {
            let put = puts
                .iter()
                .find(|put| put.0 == target)
                .unwrap_or_else(|| panic!("no {target} in {puts:?}"));
            match source {
                Some(source) => assert!(put.1.as_deref().unwrap().ends_with(source), "{put:?}"),
                None => assert_eq!(put.1, None),
            }
        }
    }

    /// A SAS signature too short to cut out of a word withholds the text that
    /// holds it, and a partial copy still says to check the destination.
    #[tokio::test]
    async fn a_short_sas_signature_is_withheld_too() {
        let (mut provider, _) = provider_on_copy_storage(&[], &[], None).await;
        provider.config.sas_token = Some(secrecy::SecretString::from("?sv=1&sig=q7Z".to_string()));
        let text = "d/aq7Zb failed".to_string();
        let shown = provider.withhold_session(&text);
        assert!(!shown.contains("q7Z"), "{shown}");
        assert!(shown.contains("withheld"), "{shown}");
        let partial = provider.withhold_session_in(ProviderError::PartialCopy(text));
        let ProviderError::PartialCopy(shown) = partial else {
            panic!("{partial:?}");
        };
        assert!(!shown.contains("q7Z"), "{shown}");
        assert!(shown.contains("check the destination"), "{shown}");
        assert_eq!(provider.withhold_session("d/b failed"), "d/b failed");
    }

    /// CodeRabbit on #1752: a pending copy is confirmed only by the blob that
    /// still carries its copy id; another writer's blob does not confirm it.
    #[tokio::test]
    async fn a_pending_copy_is_confirmed_only_by_its_own_copy_id() {
        // The started copy's id (None: the service named none), the id the
        // destination then shows, and whether the copy is confirmed.
        for (started, seen, confirmed) in [
            (Some("C1"), "C1", true),
            (Some("C1"), "C2", false),
            (None, "C1", false),
        ] {
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| async move {
                    let builder = axum::response::Response::builder();
                    match req.method().as_str() {
                        "PUT" => {
                            let builder = builder.status(202).header("x-ms-copy-status", "pending");
                            match started {
                                Some(id) => builder.header("x-ms-copy-id", id),
                                None => builder,
                            }
                        }
                        _ => builder
                            .status(200)
                            .header("x-ms-copy-status", "success")
                            .header("x-ms-copy-id", seen),
                    }
                    .body(axum::body::Body::empty())
                    .unwrap()
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            let outcome = provider
                .copy_blob(
                    "/a.txt",
                    "/b.txt",
                    false,
                    &crate::providers::NoopServerCopyObserver,
                )
                .await;
            assert_eq!(
                outcome.is_ok(),
                confirmed,
                "{started:?} {seen}: {outcome:?}"
            );
        }
    }

    /// CodeRabbit on #1752: the emptiness check does not reserve the
    /// destination, so every marker and blob is written only where nothing
    /// is: a blob another writer put there meanwhile is left untouched, and
    /// the message never asks to remove the destination wholesale.
    #[tokio::test]
    async fn a_folder_copy_never_overwrites_a_blob_that_appeared_meanwhile() {
        let (mut provider, puts) = provider_on_copy_storage(
            &[("d/", &["d/a.txt", "d/b.txt"])],
            &["/mycontainer/d/", "/mycontainer/e/b.txt"],
            None,
        )
        .await;
        let outcome = provider.server_side_copy("/d", "/e").await;
        let Err(ProviderError::PartialCopy(message)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(message.contains("left untouched"), "{message}");
        assert!(!message.contains("remove e"), "{message}");
        assert_eq!(
            puts.lock().unwrap().len(),
            3,
            "marker, a.txt, refused b.txt"
        );
    }

    /// Review of #1752: a 409 or 412 is another writer's object only under
    /// the condition's own codes; an archived source or a lease keeps its
    /// cause, and a 5xx may have been applied, so it is a partial copy even
    /// as the first write.
    #[tokio::test]
    async fn a_refused_conditional_write_names_its_real_cause() {
        for (status, code, expected) in [
            (409, "BlobAlreadyExists", "exists"),
            (412, "ConditionNotMet", "exists"),
            (412, "TargetConditionNotMet", "exists"),
            (409, "BlobArchived", "refused"),
            (412, "LeaseIdMissing", "refused"),
            (501, "NotImplemented", "refused"),
            (503, "ServerBusy", "partial"),
        ] {
            let app = axum::Router::new().fallback(axum::routing::any(move || async move {
                axum::response::Response::builder()
                    .status(status)
                    .header("x-ms-error-code", code)
                    .body(axum::body::Body::empty())
                    .unwrap()
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            for error in [
                provider.put_marker("/e", true).await.unwrap_err(),
                provider
                    .copy_blob(
                        "/d/a.txt",
                        "/e/a.txt",
                        true,
                        &crate::providers::NoopServerCopyObserver,
                    )
                    .await
                    .unwrap_err(),
            ] {
                let error = partial_blob_copy(0, 2, "d", "e", "d/a.txt", error);
                let text = error.to_string();
                let fallback = crate::copy_fallback::should_attempt_copy_fallback(&error);
                let kind = match error {
                    ProviderError::AlreadyExists(_) => "exists",
                    ProviderError::CopyRefused(_) => "refused",
                    ProviderError::PartialCopy(_) => "partial",
                    _ => "other",
                };
                assert_eq!(kind, expected, "{status} {code}: {text}");
                assert_eq!(
                    text.contains("written by someone else"),
                    expected == "exists",
                    "{text}"
                );
                assert!(expected == "exists" || text.contains(code), "{text}");
                assert!(!fallback, "{text}");
            }
        }
    }

    /// CodeRabbit on #1752: a Stop after a marker is written reports that
    /// object, so the end of the copy tells the destination is no longer
    /// empty instead of saying nothing was copied.
    #[tokio::test]
    async fn a_stop_after_a_marker_reports_it_as_copied() {
        let (mut provider, puts) = provider_on_copy_listings(FOLDER).await;
        let recorder = CopyRecorder {
            stop_after: Some(1),
            ..Default::default()
        };
        let outcome = provider
            .server_side_copy_observed("/d", "/e", &recorder)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(puts.lock().unwrap().len(), 1);
        assert_eq!(*recorder.done.lock().unwrap(), vec!["/e/"]);
        let message =
            crate::providers::server_copy_progress::stopped_copy_message(1, 4, "/d", "/e");
        assert!(message.contains("after 1 of 4 objects"), "{message}");
    }

    /// CodeRabbit on #1752: once Azure accepted a Copy Blob, a failed job,
    /// even one whose description holds a capability phrase, is a partial
    /// copy the copy pipeline never replays as a download and upload.
    #[tokio::test]
    async fn a_failure_after_azure_accepted_the_copy_never_falls_back() {
        let app = axum::Router::new().fallback(axum::routing::any(
            |req: axum::extract::Request| async move {
                let builder = axum::response::Response::builder().header("x-ms-copy-id", "C1");
                match req.method().as_str() {
                    "PUT" => builder.status(202).header("x-ms-copy-status", "pending"),
                    _ => builder
                        .status(200)
                        .header("x-ms-copy-status", "failed")
                        .header(
                            "x-ms-copy-status-description",
                            "server-side copy not supported",
                        ),
                }
                .body(axum::body::Body::empty())
                .unwrap()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let outcome = provider
            .copy_blob(
                "/a.txt",
                "/b.txt",
                false,
                &crate::providers::NoopServerCopyObserver,
            )
            .await;
        let Err(error @ ProviderError::PartialCopy(_)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(error.to_string().contains("not supported"), "{error}");
        assert!(!crate::copy_fallback::should_attempt_copy_fallback(&error));
    }

    /// Copies the folder or file `from` onto `to` as the application does.
    async fn copied_by_the_pipeline(
        provider: AzureProvider,
        from: &str,
        to: &str,
    ) -> Result<crate::transfer_dag_single_file::CopyDagOutcome, ProviderError> {
        let handle =
            crate::transfer_dag_single_file::CopyProviderHandle::required(std::sync::Arc::new(
                tokio::sync::Mutex::new(Box::new(provider) as Box<dyn StorageProvider>),
            ));
        crate::transfer_dag_single_file::execute_copy_dag(
            handle,
            from.to_string(),
            to.to_string(),
            std::sync::Arc::new(crate::transfer_dag::NoopDagObserver),
        )
        .await
    }

    /// Copies the folder `d`, whose blobs are `existing`, named with and
    /// without its final slash, to services that refuse the first write with
    /// each status and words. Returns what did not end as a refused copy with
    /// that one write.
    async fn not_ended_at_the_refusal(existing: &'static [&'static str]) -> Vec<String> {
        let mut wrong = Vec::new();
        for from in ["/d", "/d/"] {
            for (to, status) in [
                ("/NOCONDITION", 501),
                ("/NOCONDITION_WORDS", 501),
                ("/NOCONDITION_400_WORDS", 400),
                ("/NOCONDITION_405_WORDS", 405),
            ] {
                let (provider, puts) = provider_on_copy_storage(FOLDER, existing, None).await;
                let outcome = copied_by_the_pipeline(provider, from, to).await;
                let puts = puts.lock().unwrap().clone();
                let told = matches!(&outcome, Err(ProviderError::CopyRefused(text))
                    if text.contains("Nothing was copied")
                        && text.contains(&format!("HTTP {status}"))
                        && text.contains("download the folder"));
                if !told || puts != [(format!("/mycontainer{to}/"), None)] {
                    wrong.push(format!("{from} {to}: {outcome:?} after {puts:?}"));
                }
            }
        }
        wrong
    }

    /// Greptile on #1752: every write of a folder copy is sent only where
    /// nothing is. Where the service refuses such a write, the folder went
    /// file by file with writes that overwrite a blob put there meanwhile.
    /// The refusal now ends the copy at its one request, whatever its status
    /// and words. Here the folder has its marker blob, `d/`.
    #[tokio::test]
    async fn a_folder_copy_refused_at_its_first_write_is_not_tried_another_way() {
        let wrong = not_ended_at_the_refusal(&[
            "/mycontainer/d/",
            "/mycontainer/d/a.txt",
            "/mycontainer/d/sub/b.txt",
        ])
        .await;
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The same for a folder that is only a prefix: no blob is named `d/`,
    /// and it is not downloaded as a blob that does not exist either.
    #[tokio::test]
    async fn a_refused_copy_of_a_folder_without_a_marker_is_not_tried_another_way() {
        let wrong =
            not_ended_at_the_refusal(&["/mycontainer/d/a.txt", "/mycontainer/d/sub/b.txt"]).await;
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A copy whose first read fails asks whether the source is a folder only
    /// when the answer matters: an error that opens no other way is returned
    /// after its one request.
    #[tokio::test]
    async fn a_failed_first_read_lists_only_when_another_way_is_open() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (status, requests) in [(403, 1), (405, 2)] {
            let seen: std::sync::Arc<AtomicUsize> = Default::default();
            let count = std::sync::Arc::clone(&seen);
            let app = axum::Router::new().fallback(axum::routing::any(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async move {
                    axum::response::Response::builder()
                        .status(status)
                        .body(axum::body::Body::empty())
                        .unwrap()
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            let outcome = provider
                .start_server_side_copy("/d", "/e", &crate::providers::NoopServerCopyObserver)
                .await;
            assert_eq!(seen.load(Ordering::SeqCst), requests, "{status}");
            let refused = matches!(outcome, Err(ProviderError::CopyRefused(_)));
            assert_eq!(refused, status == 405, "{status}");
        }
    }

    /// The copy of one file is as it was: it carries no condition.
    #[tokio::test]
    async fn a_file_copy_asks_no_condition() {
        let (provider, puts) =
            provider_on_copy_storage(FOLDER, &["/mycontainer/d/a.txt"], None).await;
        copied_by_the_pipeline(provider, "/d/a.txt", "/NOCONDITION.txt")
            .await
            .expect("file copy");
        let puts = puts.lock().unwrap().clone();
        assert_eq!(puts.len(), 1, "{puts:?}");
        assert_eq!(puts[0].0, "/mycontainer/NOCONDITION.txt");
    }

    /// Greptile on #1752: a folder copy whose reads fail before any write is
    /// not tried another way either, though the failure's text ("Method Not
    /// Allowed") is one that sends a file through this computer.
    #[tokio::test]
    async fn a_folder_copy_that_cannot_read_is_not_tried_another_way() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        // Which read is refused: the folder's own, once it was seen to be a
        // folder, or the listing of its blobs.
        for refused in ["stat", "list"] {
            let puts: Arc<AtomicUsize> = Arc::default();
            let seen: Arc<AtomicUsize> = Arc::default();
            let app = {
                let (puts, seen) = (Arc::clone(&puts), Arc::clone(&seen));
                axum::Router::new().fallback(axum::routing::any(
                    move |req: axum::extract::Request| {
                        let (puts, seen) = (Arc::clone(&puts), Arc::clone(&seen));
                        async move {
                            let query = req.uri().query().unwrap_or("").to_string();
                            let of_source = query.contains("prefix=d%2F");
                            let (status, body) = match (req.method().as_str(), req.uri().path()) {
                                ("HEAD", "/mycontainer/d")
                                    if refused == "stat"
                                        && seen.fetch_add(1, Ordering::SeqCst) == 1 =>
                                {
                                    (405, "")
                                }
                                ("HEAD", "/mycontainer/d" | "/mycontainer/d/a.txt") => (200, ""),
                                ("GET", "/mycontainer")
                                    if refused == "list"
                                        && of_source
                                        && seen.fetch_add(1, Ordering::SeqCst) == 0 =>
                                {
                                    (405, "Method Not Allowed")
                                }
                                ("GET", "/mycontainer") if of_source => (
                                    200,
                                    "<EnumerationResults><Blobs><Blob><Name>d/a.txt</Name></Blob></Blobs></EnumerationResults>",
                                ),
                                ("GET", "/mycontainer") => (
                                    200,
                                    "<EnumerationResults><Blobs></Blobs></EnumerationResults>",
                                ),
                                ("PUT", _) => {
                                    puts.fetch_add(1, Ordering::SeqCst);
                                    (201, "")
                                }
                                _ => (404, ""),
                            };
                            axum::response::Response::builder()
                                .status(status)
                                .header("x-ms-copy-status", "success")
                                .header(
                                    "x-ms-meta-hdi_isfolder",
                                    if req.uri().path().ends_with("/d") { "true" } else { "false" },
                                )
                                .body(axum::body::Body::from(body))
                                .unwrap()
                        }
                    },
                ))
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            let outcome = copied_by_the_pipeline(provider, "/d", "/e").await;
            assert_eq!(puts.load(Ordering::SeqCst), 0, "{refused}: {outcome:?}");
            assert!(
                matches!(outcome, Err(ProviderError::CopyRefused(ref why)) if why.contains("Nothing was copied")),
                "{refused}: {outcome:?}"
            );
        }
    }

    /// Review of #1752: neither the copy's error nor its event carries the
    /// SAS signature: not when the connection drops while the status of a
    /// pending copy is read (reqwest's text holds the signed URL), and not
    /// when the endpoint echoes the signature as its error code, in its
    /// answer or in the description of a failed copy.
    #[tokio::test]
    async fn a_failed_copy_never_shows_the_sas_signature() {
        const ENCODED: &str = "c2VjcmV0U2lnbmF0dXJl%2BMTIz%3D";
        const DECODED: &str = "c2VjcmV0U2lnbmF0dXJl+MTIz=";
        #[derive(Default)]
        struct Sink(std::sync::Mutex<Vec<String>>);
        impl crate::transfer_event_sink::TransferEventSink for Sink {
            fn emit_transfer_event(&self, event: crate::TransferEvent) {
                self.0
                    .lock()
                    .unwrap()
                    .push(serde_json::to_string(&event).unwrap());
            }
        }
        for case in ["dropped", "described", "coded"] {
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| async move {
                    let path = req.uri().path().to_string();
                    let builder = axum::response::Response::builder().header("x-ms-copy-id", "C1");
                    let builder = match (req.method().as_str(), path.as_str()) {
                        ("PUT", _) if case == "coded" => {
                            builder.status(412).header("x-ms-error-code", DECODED)
                        }
                        ("PUT", _) => builder.status(202).header("x-ms-copy-status", "pending"),
                        (_, "/mycontainer/b.txt") if case == "dropped" => {
                            panic!("the connection drops")
                        }
                        (_, "/mycontainer/b.txt") => builder
                            .status(200)
                            .header("x-ms-copy-status", "failed")
                            .header("x-ms-copy-status-description", DECODED),
                        _ => builder.status(200),
                    };
                    builder.body(axum::body::Body::from(DECODED)).unwrap()
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            config.sas_token = Some(secrecy::SecretString::from(format!(
                "?sv=2024-11-04&sp=rwl&sig={ENCODED}"
            )));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            let error = if case == "coded" {
                // The conditional write of a folder copy, before its text is
                // withheld by the caller.
                provider.put_marker("/e", true).await.unwrap_err()
            } else {
                provider
                    .server_side_copy("/a.txt", "/b.txt")
                    .await
                    .unwrap_err()
            };
            if case == "coded" {
                let text = error.to_string();
                assert!(text.contains("with an unrecognized error code"), "{text}");
                let shown = conditional_write_error("Copy Blob", "/e", 412, Some(DECODED), "");
                assert!(!shown.to_string().contains(DECODED), "{shown}");
                continue;
            }
            assert!(matches!(error, ProviderError::PartialCopy(_)), "{error:?}");
            let sink = std::sync::Arc::new(Sink::default());
            let events = crate::server_copy_events::ServerCopyEvents::new(
                std::sync::Arc::clone(&sink) as _,
                "copy-1".to_string(),
                "/a.txt",
                "/b.txt",
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            );
            let answer = events.finished(Err(error)).unwrap_err();
            let sent = sink.0.lock().unwrap().join("\n");
            assert!(sent.contains("Failed to copy"), "{sent}");
            for secret in [ENCODED, DECODED] {
                assert!(!answer.contains(secret), "{case}: {answer}");
                assert!(!sent.contains(secret), "{case}: {sent}");
            }
        }
    }

    /// Greptile on #1752: only `success` confirms a copy. A 202 whose copy
    /// status is missing, unknown, failed or aborted, and a poll that reads an
    /// unknown one, counted as done, and a rename then deleted its source.
    #[tokio::test]
    async fn only_a_confirmed_copy_is_done_and_lets_a_rename_delete_its_source() {
        for (status, answered, polled, confirmed) in [
            (202, Some("success"), "", true),
            (202, Some("pending"), "success", true),
            // No status at all, on an answer that is not an acceptance.
            (201, None, "", true),
            (202, None, "", false),
            (202, Some("queued"), "", false),
            (202, Some("failed"), "", false),
            (202, Some("aborted"), "", false),
            (202, Some("pending"), "queued", false),
            (202, Some("pending"), "aborted", false),
        ] {
            let deletes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let deleted = std::sync::Arc::clone(&deletes);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| {
                    let deleted = std::sync::Arc::clone(&deleted);
                    async move {
                        let builder =
                            axum::response::Response::builder().header("x-ms-copy-id", "C1");
                        let builder = match (req.method().as_str(), answered) {
                            ("PUT", Some(named)) => {
                                builder.status(status).header("x-ms-copy-status", named)
                            }
                            ("PUT", None) => builder.status(status),
                            ("DELETE", _) => {
                                deleted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                builder.status(202)
                            }
                            ("HEAD", _) => builder.status(200).header("x-ms-copy-status", polled),
                            _ => builder.status(200),
                        };
                        let empty = "<EnumerationResults><Blobs></Blobs></EnumerationResults>";
                        builder.body(axum::body::Body::from(empty)).unwrap()
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            let case = format!("{status} {answered:?} {polled}");
            let copied = provider.server_side_copy("/a.txt", "/b.txt").await;
            assert_eq!(copied.is_ok(), confirmed, "{case}: {copied:?}");
            assert!(
                confirmed || matches!(copied, Err(ProviderError::PartialCopy(_))),
                "{case}: {copied:?}"
            );
            let renamed = provider.copy_then_delete("/a.txt", "/b.txt", true).await;
            assert_eq!(renamed.is_ok(), confirmed, "{case}: {renamed:?}");
            assert_eq!(
                deletes.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(confirmed),
                "{case}: the source goes only after a confirmed copy"
            );
        }
    }

    /// Greptile on #1752: a status read that does not answer held the wait
    /// past a Stop and past its bound, which were looked at only between
    /// two reads.
    #[tokio::test]
    async fn a_stalled_status_read_ends_with_a_stop_or_at_the_bound() {
        use crate::providers::copy_stop::fixture::Seen;
        use std::sync::atomic::Ordering;
        let reading = std::sync::Arc::new(tokio::sync::Notify::new());
        let started = std::sync::Arc::clone(&reading);
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let started = std::sync::Arc::clone(&started);
            async move {
                started.notify_one();
                std::future::pending::<()>().await;
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let provider = AzureProvider::new(test_config());
        let url = format!("http://{addr}/mycontainer/b.txt");
        let within = |secs| std::time::Duration::from_secs(secs);

        let seen = Seen::default();
        let wait = provider.poll_copy_status_within(&url, "C1", &seen, within(60));
        let press = async {
            reading.notified().await;
            seen.press_stop();
        };
        let (outcome, ()) = tokio::time::timeout(within(10), async { tokio::join!(wait, press) })
            .await
            .expect("the Stop ends the read");
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.continues.load(Ordering::SeqCst), 1);

        let seen = Seen::default();
        let wait = provider.poll_copy_status_within(&url, "C1", &seen, within(1));
        let error = tokio::time::timeout(within(10), wait)
            .await
            .expect("the bound ends the read")
            .unwrap_err();
        assert!(error.to_string().contains("timed out after 1s"), "{error}");
        assert_eq!(seen.continues.load(Ordering::SeqCst), 0);
    }

    /// A blob `d/x` beside a folder `d/x/`: two things of one path.
    const TWINS: &[(&str, &[&str])] = &[("d/", &["d/x", "d/x/"]), ("d/x/", &["d/x/b.txt"])];

    /// Greptile on #1752: a blob and a folder of one name are both copied, and
    /// both deleted: the second one listed was dropped as a repeat, and the
    /// copy or the delete still ended as a success.
    #[tokio::test]
    async fn a_blob_and_a_folder_of_one_name_are_both_copied_and_both_deleted() {
        let (mut provider, puts) = provider_on_copy_listings(TWINS).await;
        provider.server_side_copy("/d", "/e").await.expect("copied");
        let copied: Vec<String> = puts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, source)| source.is_some())
            .map(|(path, _)| path.clone())
            .collect();
        assert_eq!(copied.len(), 2, "{copied:?}");
        for blob in ["/mycontainer/e/x", "/mycontainer/e/x/b.txt"] {
            assert!(copied.iter().any(|path| path == blob), "{copied:?}");
        }

        let (mut provider, deletes) = provider_on_prefix_listings(TWINS).await;
        provider.rmdir_recursive("/d").await.expect("deleted");
        let deletes = deletes.lock().unwrap().clone();
        for blob in ["/mycontainer/d/x", "/mycontainer/d/x/b.txt"] {
            assert!(deletes.iter().any(|path| path == blob), "{deletes:?}");
        }
    }

    /// Greptile on #1752: with a blob `d` beside the folder `d/`, the folder's
    /// row copied the blob. Its trailing slash names the folder, whether or
    /// not the folder has its marker.
    #[tokio::test]
    async fn a_trailing_slash_copies_the_folder_beside_a_blob_of_its_name() {
        const BLOB: &[&str] = &["/mycontainer/d"];
        const BLOB_AND_MARKER: &[&str] = &["/mycontainer/d", "/mycontainer/d/"];
        for existing in [BLOB, BLOB_AND_MARKER] {
            let (provider, puts) = provider_on_copy_storage(FOLDER, existing, None).await;
            let handle =
                crate::transfer_dag_single_file::CopyProviderHandle::required(std::sync::Arc::new(
                    tokio::sync::Mutex::new(Box::new(provider) as Box<dyn StorageProvider>),
                ));
            crate::transfer_dag_single_file::execute_copy_dag(
                handle,
                "/d/".to_string(),
                "/e".to_string(),
                std::sync::Arc::new(crate::transfer_dag::NoopDagObserver),
            )
            .await
            .expect("folder copy");
            let mut copied: Vec<String> = puts
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, source)| source.is_some())
                .map(|(path, _)| path.clone())
                .collect();
            copied.sort();
            assert_eq!(
                copied,
                ["/mycontainer/e/a.txt", "/mycontainer/e/sub/b.txt"],
                "{existing:?}"
            );
        }
    }

    /// CodeRabbit on #1752: a copy Azure left pending does not keep the
    /// provider: it is free while the copy is waited for, and a Stop ends
    /// the wait saying that the copy goes on.
    #[tokio::test]
    async fn a_pending_copy_is_waited_for_without_the_provider() {
        use std::sync::atomic::{AtomicBool, Ordering};
        #[derive(Default)]
        struct Watch {
            accepted: tokio::sync::Notify,
            stop: AtomicBool,
            continues: AtomicBool,
        }
        impl crate::providers::ServerCopyObserver for Watch {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, _: &str, _: Option<u64>) {}
            fn should_stop(&self) -> bool {
                self.stop.load(Ordering::SeqCst)
            }
            fn server_job_accepted(&self) {
                self.accepted.notify_one();
            }
            fn server_job_continues(&self) {
                self.continues.store(true, Ordering::SeqCst);
            }
        }
        let app = axum::Router::new().fallback(axum::routing::any(
            |req: axum::extract::Request| async move {
                let status = if req.method() == "PUT" { 202 } else { 200 };
                axum::response::Response::builder()
                    .status(status)
                    .header("x-ms-copy-id", "C1")
                    .header("x-ms-copy-status", "pending")
                    .body(axum::body::Body::empty())
                    .unwrap()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let provider = std::sync::Arc::new(tokio::sync::Mutex::new(
            Box::new(provider) as Box<dyn StorageProvider>
        ));
        let watch = std::sync::Arc::new(Watch::default());
        let handle = crate::transfer_dag_single_file::CopyProviderHandle::required(
            std::sync::Arc::clone(&provider),
        )
        .with_server_copy_observer(std::sync::Arc::clone(&watch) as _);
        let copy = tokio::spawn(crate::transfer_dag_single_file::execute_copy_dag(
            handle,
            "/a.txt".to_string(),
            "/b.txt".to_string(),
            std::sync::Arc::new(crate::transfer_dag::NoopDagObserver),
        ));
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            watch.accepted.notified(),
        )
        .await
        .expect("the copy was handed over as a job");
        assert!(provider.try_lock().is_ok(), "the wait holds the provider");
        assert!(!copy.is_finished());
        watch.stop.store(true, Ordering::SeqCst);
        let outcome = copy.await.unwrap();
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(watch.continues.load(Ordering::SeqCst));
    }

    /// CodeRabbit on #1752: a Stop while the service still copies a blob of
    /// a folder ends the wait as a stop that says the service goes on, and
    /// the walk never says that the whole copy was handed over.
    #[tokio::test]
    async fn a_stop_ends_the_wait_for_a_pending_blob_of_a_folder() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        #[derive(Default)]
        struct Watch {
            stop: Arc<AtomicBool>,
            continues: AtomicBool,
            accepted: AtomicBool,
            done: std::sync::Mutex<Vec<String>>,
        }
        impl crate::providers::ServerCopyObserver for Watch {
            fn planned(&self, _: u64, _: Option<u64>) {}
            fn object_done(&self, key: &str, _: Option<u64>) {
                self.done.lock().unwrap().push(key.to_string());
            }
            fn should_stop(&self) -> bool {
                self.stop.load(Ordering::SeqCst)
            }
            fn server_job_continues(&self) {
                self.continues.store(true, Ordering::SeqCst);
            }
            fn server_job_accepted(&self) {
                self.accepted.store(true, Ordering::SeqCst);
            }
        }
        let watch = Watch::default();
        let copy_sent = Arc::clone(&watch.stop);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let copy_sent = Arc::clone(&copy_sent);
                async move {
                    let query = req.uri().query().unwrap_or("").replace("%2F", "/");
                    let builder = axum::response::Response::builder();
                    let copies = req.headers().contains_key("x-ms-copy-source");
                    let (builder, body) = match (req.method().as_str(), req.uri().path()) {
                        ("GET", _) if query.contains("prefix=d/") => (
                            builder.status(200),
                            "<EnumerationResults><Blobs><Blob><Name>d/a.txt</Name><Properties><Content-Length>4</Content-Length></Properties></Blob></Blobs></EnumerationResults>",
                        ),
                        ("GET", _) => (
                            builder.status(200),
                            "<EnumerationResults><Blobs></Blobs></EnumerationResults>",
                        ),
                        ("PUT", _) if copies => {
                            // The Stop is pressed while Azure takes the copy.
                            copy_sent.store(true, Ordering::SeqCst);
                            (
                                builder
                                    .status(202)
                                    .header("x-ms-copy-id", "C1")
                                    .header("x-ms-copy-status", "pending"),
                                "",
                            )
                        }
                        ("PUT", _) => (builder.status(201), ""),
                        ("HEAD", "/mycontainer/e/a.txt") => (
                            builder
                                .status(200)
                                .header("x-ms-copy-id", "C1")
                                .header("x-ms-copy-status", "pending"),
                            "",
                        ),
                        _ => (builder.status(404), ""),
                    };
                    builder.body(axum::body::Body::from(body)).unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.server_side_copy_observed("/d", "/e", &watch),
        )
        .await
        .expect("the Stop ends the wait");
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert!(watch.continues.load(Ordering::SeqCst));
        assert!(!watch.accepted.load(Ordering::SeqCst));
        assert_eq!(*watch.done.lock().unwrap(), vec!["/e/"]);
    }

    #[tokio::test]
    async fn a_stop_halts_a_folder_copy_between_blobs() {
        let (mut provider, puts) = provider_on_copy_listings(FOLDER).await;
        // Two markers, then one blob.
        let recorder = CopyRecorder {
            stop_after: Some(3),
            ..Default::default()
        };
        let outcome = provider
            .server_side_copy_observed("/d", "/e", &recorder)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(
            puts.lock()
                .unwrap()
                .iter()
                .filter(|p| p.1.is_some())
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_missing_folder_is_not_found_and_a_folder_is_not_copied_into_itself() {
        let (mut provider, puts) = provider_on_copy_listings(FOLDER).await;
        let missing = provider.server_side_copy("/nothing", "/e").await;
        assert!(
            matches!(missing, Err(ProviderError::NotFound(_))),
            "{missing:?}"
        );
        let inside = provider.server_side_copy("/d", "/d/inner").await;
        assert!(
            matches!(inside, Err(ProviderError::InvalidPath(_))),
            "{inside:?}"
        );
        assert!(puts.lock().unwrap().is_empty());
    }

    /// Blob names are literal, but a request URL is not: a prefix `x/../`
    /// under `x/` is a child named `..`, and a blob under it, `x/../keep`,
    /// is deleted through a URL that resolves to `keep` at the container
    /// root. A recursive delete of `x` must refuse that child, not follow it.
    #[tokio::test]
    async fn a_recursive_delete_never_follows_a_dot_dot_prefix() {
        let (mut provider, deletes) = provider_on_prefix_listings(&[
            ("x/", &["x/a.txt", "x/../"]),
            ("x/../", &["x/../keep"]),
        ])
        .await;
        let outcome = provider.rmdir_recursive("/x").await;
        let deletes = deletes.lock().unwrap().clone();
        assert!(outcome.is_err(), "{deletes:?}");
        assert!(
            deletes
                .iter()
                .all(|path| path.starts_with("/mycontainer/x/")),
            "{deletes:?}"
        );
    }

    /// Upload a 300 KB file through Put Blob to a local fixture answering
    /// `status`; returns the outcome and the progress updates.
    async fn put_blob_against_fixture(status: u16) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, temp_file, Route};
        let (base, server) = serve(vec![Route::put("/mycontainer/f.dat", status, "")]).await;
        let mut config = test_config();
        config.endpoint = Some(base);
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// #368: Put Blob, every upload up to the 100 MiB block threshold,
    /// reported only the total after Azure's answer. The bar now follows the
    /// bytes going out and reaches 100 only on success.
    #[tokio::test]
    async fn put_blob_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates) = put_blob_against_fixture(201).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) = put_blob_against_fixture(500).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    /// On a hierarchical-namespace account a directory's HEAD is 200 and
    /// carries `x-ms-meta-hdi_isfolder: true`. `stat` used to report every
    /// blob as a file, so a non-recursive delete of that directory never saw
    /// a directory.
    #[tokio::test]
    async fn stat_reads_the_hierarchical_namespace_directory_flag() {
        let app = axum::Router::new().fallback(axum::routing::any(
            |req: axum::extract::Request| async move {
                let path = req.uri().path().to_string();
                let mut response = axum::response::Response::builder()
                    .status(200)
                    .header("content-length", "0")
                    .header("content-type", "application/octet-stream");
                if path.ends_with("/folder") {
                    response = response.header("x-ms-meta-hdi_isfolder", "true");
                } else if path.ends_with("/marked-false") {
                    response = response.header("x-ms-meta-hdi_isfolder", "false");
                } else if path.ends_with("/hns-dir") {
                    response = response.header("x-ms-resource-type", "Directory");
                } else if path.ends_with("/hns-file") {
                    response = response.header("x-ms-resource-type", "file");
                }
                response.body(axum::body::Body::empty()).unwrap()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;

        let dir = provider.stat("/folder").await.expect("stat directory");
        assert!(dir.is_dir, "hdi_isfolder true is a directory");
        let file = provider.stat("/notes.txt").await.expect("stat file");
        assert!(!file.is_dir, "a blob with no flag stays a file");
        let marked = provider.stat("/marked-false").await.expect("stat");
        assert!(!marked.is_dir, "hdi_isfolder false stays a file");
        // A hierarchical-namespace account names the kind of every path in
        // `x-ms-resource-type`, with no metadata on a directory it made
        // itself: that directory was reported as a file.
        let hns_dir = provider.stat("/hns-dir").await.expect("stat");
        assert!(
            hns_dir.is_dir,
            "x-ms-resource-type directory is a directory"
        );
        let hns_file = provider.stat("/hns-file").await.expect("stat");
        assert!(!hns_file.is_dir, "x-ms-resource-type file is a file");
    }

    /// L3 of the 4.2.1 closeout: on a flat account an `hdi_isfolder` stub
    /// (AzCopy `--include-directory-stub`, data migrated from ADLS) stats as
    /// a directory since `stat` reads the flag, so `rm` goes through `rmdir`,
    /// and `rmdir_recursive` deleted only the `<path>/` marker: it answered
    /// Ok while the stub stayed. The stub itself is deleted now, and a blob
    /// without the flag that shares the folder's name is left alone.
    /// Round 2 of the 4.2.1 review: `rmdir` was `rmdir_recursive`, so a
    /// blob the caller's listing had left out went with the "empty"
    /// directory. A directory that lists anything is refused with nothing
    /// deleted; an empty one loses only its markers.
    #[tokio::test]
    async fn rmdir_refuses_a_directory_that_lists_anything_and_deletes_only_markers() {
        use std::sync::{Arc, Mutex};
        for (blobs, expect_refusal) in [("<Blob><Name>d/a.txt</Name></Blob>", true), ("", false)] {
            let log: Arc<Mutex<Vec<String>>> = Arc::default();
            let seen = Arc::clone(&log);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| {
                    let seen = Arc::clone(&seen);
                    async move {
                        let method = req.method().to_string();
                        let path = req.uri().path().to_string();
                        seen.lock().unwrap().push(format!("{method} {path}"));
                        let status = match (method.as_str(), path.as_str()) {
                            ("GET", "/mycontainer") => {
                                return axum::response::Response::builder()
                                    .status(200)
                                    .body(axum::body::Body::from(format!(
                                        "<EnumerationResults><Blobs>{blobs}</Blobs></EnumerationResults>"
                                    )))
                                    .unwrap();
                            }
                            ("HEAD", _) => 404,
                            ("DELETE", _) => 202,
                            _ => 404,
                        };
                        axum::response::Response::builder()
                            .status(status)
                            .header("content-length", "0")
                            .body(axum::body::Body::empty())
                            .unwrap()
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            let outcome = provider.rmdir("/d").await;
            let deletes: Vec<String> = log
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.starts_with("DELETE "))
                .cloned()
                .collect();
            if expect_refusal {
                assert!(
                    matches!(outcome, Err(ProviderError::DirectoryNotEmpty(_))),
                    "{outcome:?}"
                );
                assert!(deletes.is_empty(), "nothing is deleted: {deletes:?}");
            } else {
                outcome.expect("an empty directory loses its marker");
                assert_eq!(deletes, ["DELETE /mycontainer/d/"], "the marker only");
            }
        }
    }

    #[tokio::test]
    async fn removing_a_directory_deletes_its_hdi_isfolder_stub() {
        use std::sync::{Arc, Mutex};
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&log);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    seen.lock().unwrap().push(format!("{method} {path}"));
                    let mut response = axum::response::Response::builder()
                        .header("content-length", "0")
                        .header("content-type", "application/octet-stream");
                    let status = match (method.as_str(), path.as_str()) {
                        ("GET", "/mycontainer") => {
                            return axum::response::Response::builder()
                                .status(200)
                                .body(axum::body::Body::from(
                                    "<EnumerationResults><Blobs /></EnumerationResults>",
                                ))
                                .unwrap();
                        }
                        ("HEAD", "/mycontainer/stub") => {
                            response = response.header("x-ms-meta-hdi_isfolder", "true");
                            200
                        }
                        ("HEAD", "/mycontainer/plain") => 200,
                        ("DELETE", _) => 202,
                        _ => 404,
                    };
                    response
                        .status(status)
                        .body(axum::body::Body::empty())
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;

        crate::providers::delete_non_recursive(&mut provider, "/stub")
            .await
            .expect("rm of an empty stub directory");
        let deletes: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("DELETE "))
            .cloned()
            .collect();
        assert!(
            deletes
                .iter()
                .any(|line| line == "DELETE /mycontainer/stub"),
            "the stub blob must be deleted, not only its marker: {deletes:?}"
        );

        log.lock().unwrap().clear();
        provider
            .rmdir_recursive("/plain")
            .await
            .expect("a folder whose name a flagless blob also holds");
        let deletes: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("DELETE "))
            .cloned()
            .collect();
        assert_eq!(
            deletes,
            ["DELETE /mycontainer/plain/"],
            "a blob without the flag is a file, not this folder"
        );

        log.lock().unwrap().clear();
        provider
            .rmdir_recursive("/gone")
            .await
            .expect("a HEAD 404 is the normal case of a prefix-only folder");

        // With a trailing slash the flag check sent its HEAD to `stub/`, the
        // marker deleted just before, got a 404, and the stub stayed while
        // the call answered Ok. The check asks the blob without the slash.
        log.lock().unwrap().clear();
        provider
            .rmdir_recursive("/stub/")
            .await
            .expect("rm -r of the stub named with a trailing slash");
        let requests = log.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|line| line == "DELETE /mycontainer/stub"),
            "the stub blob must be deleted whatever the caller's slash: {requests:?}"
        );
    }

    /// The stub is deleted only as it was when its HEAD identified it: the
    /// DELETE carries that answer's ETag in `If-Match`. A stub another client
    /// replaced with an ordinary blob between the HEAD and the DELETE was
    /// deleted; the service now answers 412 and nothing is deleted.
    #[tokio::test]
    async fn a_directory_stub_changed_since_it_was_checked_is_not_deleted() {
        use std::sync::{Arc, Mutex};
        for (checked, deleted_expected) in [("\"v1\"", false), ("\"v2\"", true)] {
            let deletes: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
            let seen = Arc::clone(&deletes);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| {
                    let seen = Arc::clone(&seen);
                    async move {
                        // The blob now there is `"v2"`; its HEAD answers the
                        // ETag the flag check saw, `checked`.
                        let current = "\"v2\"";
                        let method = req.method().to_string();
                        let path = req.uri().path().to_string();
                        let if_match = req
                            .headers()
                            .get("if-match")
                            .map(|v| v.to_str().unwrap().to_string());
                        let reply = axum::response::Response::builder()
                            .header("content-length", "0")
                            .header("content-type", "application/octet-stream");
                        match (method.as_str(), path.as_str()) {
                            ("GET", "/mycontainer") => axum::response::Response::builder()
                                .status(200)
                                .body(axum::body::Body::from(
                                    "<EnumerationResults><Blobs /></EnumerationResults>",
                                ))
                                .unwrap(),
                            ("HEAD", "/mycontainer/stub") => reply
                                .status(200)
                                .header("etag", checked)
                                .header("x-ms-meta-hdi_isfolder", "true")
                                .body(axum::body::Body::empty())
                                .unwrap(),
                            ("DELETE", "/mycontainer/stub") => {
                                let refused = if_match.as_deref().is_some_and(|tag| tag != current);
                                if !refused {
                                    seen.lock().unwrap().push(if_match);
                                }
                                let status = if refused { 412 } else { 202 };
                                let reply = if refused {
                                    reply.header("x-ms-error-code", "ConditionNotMet")
                                } else {
                                    reply
                                };
                                reply
                                    .status(status)
                                    .body(axum::body::Body::empty())
                                    .unwrap()
                            }
                            ("DELETE", _) => {
                                reply.status(404).body(axum::body::Body::empty()).unwrap()
                            }
                            _ => reply.status(404).body(axum::body::Body::empty()).unwrap(),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut config = test_config();
            config.endpoint = Some(format!("http://{addr}"));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;

            let outcome = provider.rmdir_recursive("/stub").await;
            let deleted = deletes.lock().unwrap().clone();
            if deleted_expected {
                outcome.expect("an unchanged stub is deleted");
                assert_eq!(
                    deleted,
                    [Some(checked.to_string())],
                    "the DELETE carries the ETag its check saw"
                );
            } else {
                assert!(
                    deleted.is_empty(),
                    "a stub changed since its check must not be deleted: {outcome:?}"
                );
                let error = outcome.expect_err("a changed stub is refused");
                assert!(error.to_string().contains("changed"), "{error}");
            }
        }
    }

    /// Copy Blob overwrote the destination: a rename onto an existing blob
    /// replaced it and reported success. The copy now carries
    /// `If-None-Match: *`, so the refusal comes from the same request that
    /// would write, with no window between a look and the copy.
    #[tokio::test]
    async fn rename_refuses_an_existing_destination_in_the_copy_itself() {
        let (mut provider, log) = provider_on_blob_service(&["b.txt"]).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let log = log.lock().unwrap().clone();
        assert_eq!(
            log,
            ["GET /mycontainer ", "PUT /mycontainer/b.txt *"],
            "{log:?}"
        );
    }

    /// `replace` is the verb for "put this over that" and copies without
    /// the condition, then deletes the source.
    #[tokio::test]
    async fn replace_copies_over_an_existing_destination() {
        let (mut provider, log) = provider_on_blob_service(&["b.txt"]).await;
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        let log = log.lock().unwrap().clone();
        assert_eq!(
            log,
            [
                "GET /mycontainer ",
                "PUT /mycontainer/b.txt ",
                "DELETE /mycontainer/a.txt "
            ],
            "{log:?}"
        );
    }

    /// A folder is only the prefix of the blobs under it, so the copy
    /// condition found no blob `d` and the copy put a blob `d` beside the
    /// folder `d/`. A rename or a replace of a file onto it is refused
    /// before any copy.
    #[tokio::test]
    async fn a_file_onto_a_prefix_folder_is_refused_before_any_copy() {
        let (mut provider, log) = provider_on_blob_service(&["d/x.txt"]).await;
        let renamed = provider.rename("/a.txt", "/d").await;
        let replaced = provider.replace("/a.txt", "/d").await;
        // With a trailing slash the copy went into the folder marker blob
        // `d/`, which no listing shows and `rm -r d` deletes.
        let slashed = provider.rename("/a.txt", "/d/").await;
        for outcome in [renamed, replaced, slashed] {
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{outcome:?}"
            );
        }
        let log = log.lock().unwrap().clone();
        assert!(!log.iter().any(|r| r.starts_with("PUT")), "{log:?}");
    }

    /// A folder is no blob Copy Blob can move: renaming one failed with
    /// "Copy failed: 404". It is NotSupported, saying so.
    #[tokio::test]
    async fn a_folder_source_is_not_supported_not_a_failed_copy() {
        let (mut provider, _) = provider_on_blob_service(&["d/", "d/x.txt"]).await;
        let outcome = provider.rename("/d/", "/e/").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotSupported(ref m)) if m.contains("folder")),
            "{outcome:?}"
        );
    }

    /// The copy took the source without its trailing slash, the delete took
    /// it with the slash: it deleted `a.txt/`, not the blob copied.
    #[tokio::test]
    async fn a_source_with_a_trailing_slash_deletes_the_blob_it_copied() {
        let (mut provider, log) = provider_on_blob_service(&[]).await;
        provider.rename("/a.txt/", "/b.txt").await.expect("rename");
        let log = log.lock().unwrap().clone();
        assert_eq!(
            log,
            [
                "GET /mycontainer ",
                "PUT /mycontainer/b.txt *",
                "DELETE /mycontainer/a.txt "
            ],
            "{log:?}"
        );
    }

    /// Azure may answer a page with no blob and a continuation marker: read
    /// as "no folder", the copy put a blob `e` beside the folder `e/`.
    #[tokio::test]
    async fn a_folder_found_on_a_later_page_is_still_a_folder() {
        let (mut provider, log) = provider_on_blob_service(&["e/x.txt"]).await;
        let outcome = provider.rename("/a.txt", "/e").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let log = log.lock().unwrap().clone();
        assert!(!log.iter().any(|r| r.starts_with("PUT")), "{log:?}");
    }

    #[test]
    fn a_listing_names_a_blob_only_when_it_holds_one() {
        assert!(lists_a_blob(
            "<EnumerationResults><Blobs><Blob><Name>d/</Name></Blob></Blobs></EnumerationResults>"
        ));
        assert!(!lists_a_blob(
            "<EnumerationResults><Blobs /><NextMarker /></EnumerationResults>"
        ));
    }

    /// Headers with a fixed date and the API version, plus `extra`.
    fn signed_headers(extra: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ms-date",
            HeaderValue::from_static("Sat, 26 Sep 2026 12:00:00 GMT"),
        );
        headers.insert("x-ms-version", HeaderValue::from_static(API_VERSION));
        for (name, value) in extra {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        headers
    }

    /// The conditional Copy Blob of a rename carries `If-None-Match: *`,
    /// which Shared Key signs in the tenth line of the string to sign. A
    /// request that carries it and signs the line empty is a 403.
    #[test]
    fn shared_key_signs_if_none_match_in_its_own_line() {
        let provider = AzureProvider::new(test_config());
        let url = "https://myacc.blob.core.windows.net/mycontainer/b.txt";
        let signed = provider
            .string_to_sign("PUT", url, &signed_headers(&[("if-none-match", "*")]), 0)
            .unwrap();
        assert_eq!(
            signed,
            format!(
                "PUT\n\n\n\n\n\n\n\n\n*\n\n\n\
                 x-ms-date:Sat, 26 Sep 2026 12:00:00 GMT\nx-ms-version:{API_VERSION}\n\
                 /myacc/mycontainer/b.txt"
            )
        );
    }

    /// The delete of a directory stub carries the ETag its check saw in
    /// `If-Match`, which Shared Key signs in the ninth line. Signed empty,
    /// the delete would be refused with 403 on a shared key.
    #[test]
    fn shared_key_signs_if_match_in_its_own_line() {
        let provider = AzureProvider::new(test_config());
        let url = "https://myacc.blob.core.windows.net/mycontainer/stub";
        let signed = provider
            .string_to_sign(
                "DELETE",
                url,
                &signed_headers(&[("if-match", "\"0x8DC\"")]),
                0,
            )
            .unwrap();
        assert_eq!(
            signed,
            format!(
                "DELETE\n\n\n\n\n\n\n\n\"0x8DC\"\n\n\n\n\
                 x-ms-date:Sat, 26 Sep 2026 12:00:00 GMT\nx-ms-version:{API_VERSION}\n\
                 /myacc/mycontainer/stub"
            )
        );
    }

    /// A resumed download sends `Range: bytes=N-`, which Shared Key signs in
    /// the twelfth line. It was signed empty, so every resume with a shared
    /// key was refused with 403 (SAS tokens do not sign it).
    #[test]
    fn shared_key_signs_range_in_its_own_line() {
        let provider = AzureProvider::new(test_config());
        let url = "https://myacc.blob.core.windows.net/mycontainer/b.txt";
        let signed = provider
            .string_to_sign("GET", url, &signed_headers(&[("range", "bytes=5-")]), 0)
            .unwrap();
        assert_eq!(
            signed,
            format!(
                "GET\n\n\n\n\n\n\n\n\n\n\nbytes=5-\n\
                 x-ms-date:Sat, 26 Sep 2026 12:00:00 GMT\nx-ms-version:{API_VERSION}\n\
                 /myacc/mycontainer/b.txt"
            )
        );
    }

    #[test]
    fn blob_endpoint_defaults_to_azure_and_respects_custom() {
        let c = test_config();
        assert_eq!(c.blob_endpoint(), "https://myacc.blob.core.windows.net");

        let mut c2 = test_config();
        c2.endpoint = Some("blob.local:10000".to_string());
        assert_eq!(c2.blob_endpoint(), "https://blob.local:10000");

        let mut c3 = test_config();
        c3.endpoint = Some("http://azurite:10000".to_string());
        assert_eq!(c3.blob_endpoint(), "http://azurite:10000");
    }

    #[test]
    fn parse_azure_xml_error_extracts_code_and_first_message_line() {
        let xml = r#"<?xml version="1.0"?><Error>
            <Code>BlobNotFound</Code>
            <Message>The specified blob does not exist.
RequestId:abc-123
Time:2026-01-01</Message>
        </Error>"#;
        let formatted = parse_azure_xml_error(xml);
        assert!(formatted.starts_with("BlobNotFound:"));
        assert!(formatted.contains("specified blob"));
        assert!(!formatted.contains("RequestId"));
    }

    #[test]
    fn parse_azure_xml_error_falls_back_when_no_code_element() {
        // Plain body (not Azure XML): falls back to sanitize_api_error
        let out = parse_azure_xml_error("plain text error");
        assert!(!out.is_empty());
    }

    #[test]
    fn build_canonical_headers_lowercases_sorts_and_filters_xms() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ms-version", HeaderValue::from_static("2024-11-04"));
        headers.insert("x-ms-date", HeaderValue::from_static("Mon, 01 Jan 2026"));
        headers.insert("x-ms-blob-type", HeaderValue::from_static("BlockBlob"));
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        headers.insert("authorization", HeaderValue::from_static("Bearer xyz"));

        let canonical = AzureProvider::build_canonical_headers(&headers);
        // Only x-ms-* headers, sorted alphabetically
        let lines: Vec<&str> = canonical.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("x-ms-blob-type:"));
        assert!(lines[1].starts_with("x-ms-date:"));
        assert!(lines[2].starts_with("x-ms-version:"));
        // No non-xms headers
        assert!(!canonical.contains("content-type"));
        assert!(!canonical.contains("authorization"));
    }

    #[test]
    fn build_canonical_headers_is_empty_when_no_xms_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("text/plain"));
        assert_eq!(AzureProvider::build_canonical_headers(&headers), "");
    }

    #[test]
    fn blob_url_prefixes_container_and_endpoint() {
        let p = AzureProvider::new(test_config());
        assert_eq!(
            p.blob_url("folder/file.txt"),
            "https://myacc.blob.core.windows.net/mycontainer/folder/file.txt"
        );
        assert_eq!(
            p.blob_url(""),
            "https://myacc.blob.core.windows.net/mycontainer"
        );
        assert_eq!(
            p.blob_url("/leading-slash/file"),
            "https://myacc.blob.core.windows.net/mycontainer/leading-slash/file"
        );
    }

    /// #1506 Requested 167, Azure side: a name with `#`, `?`, `%`, a space or
    /// a non-ASCII character reaches the wire encoded once, and Shared Key
    /// signs the same path the server receives.
    #[test]
    fn blob_url_encodes_the_blob_name_once_and_shared_key_signs_it() {
        let p = AzureProvider::new(test_config());
        let url = p.blob_url("dir with space/a#b?c%41 \u{e9}+&.txt");
        assert_eq!(
            url,
            "https://myacc.blob.core.windows.net/mycontainer/dir%20with%20space/a%23b%3Fc%2541%20%C3%A9%2B%26.txt"
        );
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(
            parsed.query(),
            None,
            "a `?` in the name must not start a query"
        );
        assert_eq!(
            parsed.fragment(),
            None,
            "a `#` in the name must not cut the URL"
        );
        let to_sign = p
            .string_to_sign("DELETE", &url, &signed_headers(&[]), 0)
            .unwrap();
        assert!(
            to_sign.ends_with(&format!("/myacc{}", parsed.path())),
            "{to_sign}"
        );
        assert!(!to_sign.contains("%25%"), "encoded twice: {to_sign}");
    }

    /// The SAS share URL carries the encoded name; the plain names of the
    /// existing tests are unchanged.
    #[tokio::test]
    async fn share_link_url_carries_the_encoded_blob_name() {
        let mut p = AzureProvider::new(test_config());
        let link = p
            .create_share_link(
                "/a#b %41.txt",
                ShareLinkOptions {
                    expires_in_secs: Some(3600),
                    password: None,
                    permissions: None,
                },
            )
            .await
            .unwrap();
        assert!(
            link.url.starts_with(
                "https://myacc.blob.core.windows.net/mycontainer/a%23b%20%2541.txt?sp=r&"
            ),
            "{}",
            link.url
        );
    }

    #[test]
    fn resolve_blob_path_joins_relative_against_current_prefix() {
        let mut p = AzureProvider::new(test_config());
        p.current_prefix = "project/".to_string();

        assert_eq!(p.resolve_blob_path("."), "project/");
        assert_eq!(p.resolve_blob_path(""), "project/");
        // absolute paths strip leading slashes and bypass current_prefix
        assert_eq!(p.resolve_blob_path("/other/file"), "other/file");
        // relative joins against current_prefix
        assert_eq!(p.resolve_blob_path("sub/file.txt"), "project/sub/file.txt");

        // empty current_prefix
        let p2 = AzureProvider::new(test_config());
        assert_eq!(p2.resolve_blob_path("child"), "child");
    }

    #[test]
    fn dag_block_id_is_fixed_width_and_rejects_zero() {
        let first = AzureProvider::dag_block_id(1).unwrap();
        let later = AzureProvider::dag_block_id(42).unwrap();

        assert_eq!(first.len(), later.len());
        assert_eq!(
            String::from_utf8(BASE64.decode(first.as_bytes()).unwrap()).unwrap(),
            "00000000000000000001"
        );
        assert!(matches!(
            AzureProvider::dag_block_id(0),
            Err(ProviderError::InvalidConfig(_))
        ));
    }

    #[test]
    fn transfer_hints_advertise_dag_multipart_for_azure() {
        let p = AzureProvider::new(test_config());
        let hints = p.transfer_optimization_hints();

        assert!(hints.supports_multipart);
        // Fan-out only kicks in at the DAG threshold (200 MiB); below it Azure
        // stays single-shot (audit Patch Set 2).
        assert_eq!(hints.multipart_threshold, DAG_MULTIPART_THRESHOLD);
        assert_eq!(hints.multipart_part_size, DAG_MULTIPART_BLOCK_SIZE);
        assert_eq!(hints.multipart_max_parallel, DAG_MULTIPART_MAX_PARALLEL);
        assert!(hints.supports_range_download);
        assert!(hints.supports_resume_download);
    }

    #[test]
    fn upload_concurrency_reaches_the_dag_hint_without_moving_its_default() {
        // `--azure-upload-concurrency` only reaches the DAG engine through
        // this hint, and the DAG is the default engine.
        let mut p = AzureProvider::new(test_config());
        assert_eq!(
            p.transfer_optimization_hints().multipart_max_parallel,
            DAG_MULTIPART_MAX_PARALLEL,
            "untouched, the DAG keeps its own fan-out, not the sequential helper's 1"
        );
        p.set_upload_concurrency(8);
        assert_eq!(p.transfer_optimization_hints().multipart_max_parallel, 8);
        p.set_upload_concurrency(0); // reset
        assert_eq!(
            p.transfer_optimization_hints().multipart_max_parallel,
            DAG_MULTIPART_MAX_PARALLEL
        );
    }

    #[tokio::test]
    async fn begin_multipart_upload_resolves_path_for_handle() {
        let mut p = AzureProvider::new(test_config());
        p.connected = true;
        p.current_prefix = "project/".to_string();

        let handle = StorageProvider::begin_multipart_upload(&mut p, "asset.bin", 10, None, None)
            .await
            .unwrap();

        assert_eq!(handle.remote_path, "project/asset.bin");
        assert!(!handle.upload_id.is_empty());
    }

    // ---------------------------------------------------------------------
    // KE-E2: Azure Retry-After detection (Sprint K1)
    // ---------------------------------------------------------------------

    #[test]
    fn azure_is_rate_limited_recognises_429() {
        assert!(azure_is_rate_limited(429, ""));
        assert!(azure_is_rate_limited(429, "any body"));
    }

    #[test]
    fn azure_is_rate_limited_recognises_503_server_busy() {
        let body = r#"<?xml version="1.0" encoding="utf-8"?><Error><Code>ServerBusy</Code><Message>The server is busy.</Message></Error>"#;
        assert!(azure_is_rate_limited(503, body));
    }

    #[test]
    fn azure_is_rate_limited_rejects_503_other_codes() {
        // InternalError / OperationTimedOut are transient, not throttle signals.
        let internal = r#"<Error><Code>InternalError</Code></Error>"#;
        let timeout = r#"<Error><Code>OperationTimedOut</Code></Error>"#;
        assert!(!azure_is_rate_limited(503, internal));
        assert!(!azure_is_rate_limited(503, timeout));
        assert!(!azure_is_rate_limited(503, ""));
    }

    #[test]
    fn azure_is_rate_limited_rejects_non_throttle_status() {
        assert!(!azure_is_rate_limited(500, "<Code>ServerBusy</Code>"));
        assert!(!azure_is_rate_limited(404, ""));
        assert!(!azure_is_rate_limited(200, "<Code>ServerBusy</Code>"));
    }

    #[test]
    fn azure_retry_marker_tail_emits_marker_on_429_with_header() {
        let tail = azure_retry_marker_tail(429, "", Some("8")).expect("rate-limited + hint");
        assert!(tail.contains("retry-after-secs=8"));
    }

    #[test]
    fn azure_retry_marker_tail_emits_marker_on_503_server_busy_with_header() {
        let body = r#"<Error><Code>ServerBusy</Code></Error>"#;
        let tail = azure_retry_marker_tail(503, body, Some("20")).expect("ServerBusy + hint");
        assert!(tail.contains("retry-after-secs=20"));
    }

    #[test]
    fn azure_retry_marker_tail_returns_none_without_header() {
        assert_eq!(azure_retry_marker_tail(429, "", None), None);
        assert_eq!(azure_retry_marker_tail(429, "", Some("")), None);
        assert_eq!(azure_retry_marker_tail(429, "", Some("abc")), None);
    }

    #[test]
    fn azure_retry_marker_tail_returns_none_when_not_rate_limited() {
        assert_eq!(azure_retry_marker_tail(500, "boom", Some("30")), None);
        assert_eq!(
            azure_retry_marker_tail(503, r#"<Code>InternalError</Code>"#, Some("30")),
            None
        );
    }

    #[test]
    fn format_azure_error_appends_marker_on_throttle() {
        let body = r#"<Error><Code>ServerBusy</Code><Message>Slow down</Message></Error>"#;
        let msg = format_azure_error(
            "Put Block failed",
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            body,
            Some("12"),
        );
        assert!(msg.contains("Put Block failed"));
        assert!(msg.contains("ServerBusy"));
        assert!(msg.contains("retry-after-secs=12"));
    }

    #[test]
    fn format_azure_error_omits_marker_on_non_throttle() {
        let body = r#"<Error><Code>BlobNotFound</Code></Error>"#;
        let msg = format_azure_error(
            "Get Blob failed",
            reqwest::StatusCode::NOT_FOUND,
            body,
            Some("12"),
        );
        assert!(msg.contains("BlobNotFound"));
        assert!(!msg.contains("retry-after-secs"));
    }

    // ── KE-B4 per-backend Azure knob tests ─────────────────────────────

    fn test_provider() -> AzureProvider {
        AzureProvider::new(test_config())
    }

    /// KE-B4.1: default concurrency is 1 (sequential, historical) and
    /// `set_upload_concurrency` clamps to `[1, MAX]`. `0` resets to default.
    #[test]
    fn set_upload_concurrency_clamps_and_resets() {
        let mut p = test_provider();
        assert_eq!(
            p.effective_upload_concurrency(),
            AzureProvider::UPLOAD_CONCURRENCY_DEFAULT
        );

        p.set_upload_concurrency(4);
        assert_eq!(p.effective_upload_concurrency(), 4);

        p.set_upload_concurrency(999);
        assert_eq!(
            p.effective_upload_concurrency(),
            AzureProvider::UPLOAD_CONCURRENCY_MAX
        );

        p.set_upload_concurrency(0);
        assert_eq!(
            p.effective_upload_concurrency(),
            AzureProvider::UPLOAD_CONCURRENCY_DEFAULT
        );
    }

    /// KE-B4.2: `set_disable_checksum` toggles the flag. Structurally
    /// wired but no observable upload effect today.
    #[test]
    fn set_disable_checksum_toggles_flag() {
        let mut p = test_provider();
        assert!(!p.disable_checksum);
        p.set_disable_checksum(true);
        assert!(p.disable_checksum);
        p.set_disable_checksum(false);
        assert!(!p.disable_checksum);
    }

    /// KE-B4.3: `set_access_tier` accepts non-empty strings and stores
    /// them; whitespace-only normalises to None. `effective_access_tier`
    /// returns None when no override is set.
    #[test]
    fn set_access_tier_stores_and_clears() {
        let mut p = test_provider();
        assert!(p.effective_access_tier().is_none());

        p.set_access_tier(Some("Cool".to_string()));
        assert_eq!(p.effective_access_tier(), Some("Cool"));

        p.set_access_tier(Some("Archive".to_string()));
        assert_eq!(p.effective_access_tier(), Some("Archive"));

        // Whitespace-only normalises to None
        p.set_access_tier(Some("   ".to_string()));
        assert!(p.effective_access_tier().is_none());

        // Vendor / future tier passes through
        p.set_access_tier(Some("Premium".to_string()));
        assert_eq!(p.effective_access_tier(), Some("Premium"));

        p.set_access_tier(None);
        assert!(p.effective_access_tier().is_none());
    }

    /// KE-B4.4: `set_archive_tier_delete` toggles the flag.
    #[test]
    fn set_archive_tier_delete_toggles_flag() {
        let mut p = test_provider();
        assert!(!p.archive_tier_delete);
        p.set_archive_tier_delete(true);
        assert!(p.archive_tier_delete);
        p.set_archive_tier_delete(false);
        assert!(!p.archive_tier_delete);
    }

    /// KE-B4: Clone preserves all the runtime knob state. Concurrency
    /// override survives clone because `upload_blocks` spawns clones of
    /// `self` into the JoinSet workers and each must see the same knob.
    #[test]
    fn clone_preserves_runtime_knobs() {
        let mut p = test_provider();
        p.set_upload_concurrency(8);
        p.set_disable_checksum(true);
        p.set_access_tier(Some("Cool".to_string()));
        p.set_archive_tier_delete(true);

        let q = p.clone();
        assert_eq!(q.effective_upload_concurrency(), 8);
        assert!(q.disable_checksum);
        assert_eq!(q.effective_access_tier(), Some("Cool"));
        assert!(q.archive_tier_delete);
    }

    // ── Row 4: offline XML listing parser (body -> entries) ────────────
    // parse_blob_list is the body->struct half of the provider; these lock
    // its behaviour without any live HTTP (deterministic, CI-safe).

    /// A real "List Blobs" page (root prefix): one virtual directory, one
    /// direct blob with size + Last-Modified, one DEEPER blob that must be
    /// filtered out (it lives under the virtual dir, not at this level), and
    /// a NextMarker signalling another page.
    #[test]
    fn parse_blob_list_extracts_dirs_files_and_pagination_marker() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults ServiceEndpoint="https://myacc.blob.core.windows.net/" ContainerName="mycontainer">
  <Blobs>
    <BlobPrefix>
      <Name>photos/</Name>
    </BlobPrefix>
    <Blob>
      <Name>readme.txt</Name>
      <Properties>
        <Last-Modified>Mon, 01 Jan 2026 12:00:00 GMT</Last-Modified>
        <Content-Length>1234</Content-Length>
        <Content-Type>text/plain</Content-Type>
        <BlobType>BlockBlob</BlobType>
      </Properties>
    </Blob>
    <Blob>
      <Name>photos/deep.jpg</Name>
      <Properties>
        <Content-Length>9999</Content-Length>
      </Properties>
    </Blob>
  </Blobs>
  <NextMarker>2!ABC</NextMarker>
</EnumerationResults>"#;

        let (items, marker) = AzureProvider::parse_blob_list(xml, "").unwrap();

        // The nested blob (photos/deep.jpg) is filtered -> only the prefix and
        // the top-level file survive.
        assert_eq!(items.len(), 2, "nested blob must be filtered out");

        let dir = items
            .iter()
            .find(|i| i.is_prefix)
            .expect("the virtual directory must be present");
        assert_eq!(dir.name, "photos");
        assert_eq!(dir.size, 0);

        let file = items
            .iter()
            .find(|i| !i.is_prefix)
            .expect("the top-level blob must be present");
        assert_eq!(file.name, "readme.txt");
        assert_eq!(file.size, 1234);
        assert_eq!(
            file.last_modified.as_deref(),
            Some("Mon, 01 Jan 2026 12:00:00 GMT")
        );

        assert!(!items.iter().any(|i| i.name.contains("deep")));
        assert_eq!(marker.as_deref(), Some("2!ABC"));
    }

    /// Inside a sub-prefix the LISTED prefix is stripped from every entry,
    /// and an absent NextMarker yields None (last page).
    #[test]
    fn parse_blob_list_strips_listed_prefix_and_reports_last_page() {
        let xml = r#"<?xml version="1.0"?>
<EnumerationResults>
  <Blobs>
    <Blob>
      <Name>photos/sunset.jpg</Name>
      <Properties>
        <Content-Length>2048</Content-Length>
      </Properties>
    </Blob>
    <BlobPrefix>
      <Name>photos/2026/</Name>
    </BlobPrefix>
  </Blobs>
</EnumerationResults>"#;

        let (items, marker) = AzureProvider::parse_blob_list(xml, "photos/").unwrap();
        assert_eq!(items.len(), 2);

        let file = items.iter().find(|i| !i.is_prefix).unwrap();
        assert_eq!(file.name, "sunset.jpg", "listed prefix must be stripped");
        assert_eq!(file.size, 2048);

        let dir = items.iter().find(|i| i.is_prefix).unwrap();
        assert_eq!(dir.name, "2026", "sub-prefix relative to the listed prefix");

        assert_eq!(marker, None, "no NextMarker -> last page");
    }

    /// HNS and flat directory markers must agree with `stat`.
    ///
    /// List Blobs on API 2020-10-02 and later (this client sends 2024-11-04)
    /// puts `<ResourceType>file|directory</ResourceType>` in `Properties` for
    /// a hierarchical namespace. `hdi_isfolder` is metadata and is present
    /// only when the request asked `include=metadata`. A zero-byte blob with
    /// neither flag stays a file. A BlobPrefix and a directory blob for the
    /// same name collapse to one directory; a real file that shares that
    /// display name stays beside the directory. Listing `photos/` drops the
    /// parent blob `photos` that HNS echoes back.
    #[test]
    fn parse_blob_list_classifies_hns_directories_without_promoting_files() {
        let root = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults>
  <Blobs>
    <Blob>
      <Name>empty-dir</Name>
      <Properties>
        <Last-Modified>Mon, 01 Jan 2026 12:00:00 GMT</Last-Modified>
        <Content-Length>0</Content-Length>
        <ResourceType>directory</ResourceType>
      </Properties>
    </Blob>
    <BlobPrefix><Name>empty-dir/</Name></BlobPrefix>
    <Blob>
      <Name>zero.bin</Name>
      <Properties>
        <Content-Length>0</Content-Length>
        <ResourceType>file</ResourceType>
      </Properties>
    </Blob>
    <Blob>
      <Name>stub</Name>
      <Properties><Content-Length>0</Content-Length></Properties>
      <Metadata><hdi_isfolder>true</hdi_isfolder></Metadata>
    </Blob>
    <Blob>
      <Name>not-a-stub</Name>
      <Properties><Content-Length>0</Content-Length></Properties>
      <Metadata><hdi_isfolder>false</hdi_isfolder></Metadata>
    </Blob>
    <Blob>
      <Name>file-wins</Name>
      <Properties>
        <Content-Length>0</Content-Length>
        <ResourceType>file</ResourceType>
      </Properties>
      <Metadata><hdi_isfolder>TRUE</hdi_isfolder></Metadata>
    </Blob>
    <Blob>
      <Name>photos</Name>
      <Properties><Content-Length>8</Content-Length><ResourceType>file</ResourceType></Properties>
    </Blob>
    <BlobPrefix><Name>photos/</Name></BlobPrefix>
    <Blob>
      <Name>a&amp; &amp;b.txt</Name>
      <Properties><Content-Length>3</Content-Length></Properties>
    </Blob>
  </Blobs>
  <NextMarker>page-2</NextMarker>
</EnumerationResults>"#;

        let (items, marker) = AzureProvider::parse_blob_list(root, "").unwrap();
        assert_eq!(marker.as_deref(), Some("page-2"));

        let find = |name: &str| {
            items
                .iter()
                .filter(|item| item.name == name)
                .collect::<Vec<_>>()
        };

        let empty = find("empty-dir");
        assert_eq!(
            empty.len(),
            1,
            "directory blob and BlobPrefix are one entry"
        );
        assert!(empty[0].is_prefix, "ResourceType directory is a directory");
        assert_eq!(
            empty[0].last_modified.as_deref(),
            Some("Mon, 01 Jan 2026 12:00:00 GMT")
        );

        let zero = find("zero.bin");
        assert_eq!(zero.len(), 1);
        assert!(!zero[0].is_prefix, "a zero-byte file stays a file");

        assert!(
            find("stub")[0].is_prefix,
            "hdi_isfolder true is a directory"
        );
        assert!(
            !find("not-a-stub")[0].is_prefix,
            "hdi_isfolder false stays a file"
        );
        assert!(
            !find("file-wins")[0].is_prefix,
            "ResourceType file wins over hdi_isfolder"
        );

        let photos = find("photos");
        assert_eq!(photos.len(), 2, "a file and a virtual directory both stay");
        assert!(photos.iter().any(|item| item.is_prefix));
        assert!(photos.iter().any(|item| !item.is_prefix && item.size == 8));

        let named = find("a& &b.txt");
        assert_eq!(named.len(), 1);
        assert!(!named[0].is_prefix);

        let nested = r#"<?xml version="1.0"?>
<EnumerationResults>
  <Blobs>
    <Blob>
      <Name>photos</Name>
      <Properties>
        <ResourceType>Directory</ResourceType>
        <Content-Length>0</Content-Length>
      </Properties>
    </Blob>
    <Blob>
      <Name>photos/empty</Name>
      <Properties>
        <ResourceType>Directory</ResourceType>
        <Content-Length>0</Content-Length>
      </Properties>
    </Blob>
    <Blob>
      <Name>photos/zero.bin</Name>
      <Properties>
        <ResourceType>file</ResourceType>
        <Content-Length>0</Content-Length>
      </Properties>
    </Blob>
    <BlobPrefix><Name>photos/nested/</Name></BlobPrefix>
    <Blob>
      <Name>photos/deep/hidden.txt</Name>
      <Properties><Content-Length>1</Content-Length></Properties>
    </Blob>
  </Blobs>
</EnumerationResults>"#;
        let (children, marker) = AzureProvider::parse_blob_list(nested, "photos/").unwrap();
        assert_eq!(marker, None);
        assert!(
            !children.iter().any(|item| item.name == "photos"),
            "the HNS parent blob is not a child of itself"
        );
        assert!(
            !children.iter().any(|item| item.name.contains("hidden")),
            "deeper blobs stay filtered"
        );
        assert_eq!(children.len(), 3, "{children:?}");
        assert!(children
            .iter()
            .any(|item| item.name == "empty" && item.is_prefix));
        assert!(children
            .iter()
            .any(|item| item.name == "zero.bin" && !item.is_prefix));
        assert!(children
            .iter()
            .any(|item| item.name == "nested" && item.is_prefix));
    }

    /// Requested 141: a value split by a reference is one value. The size of a
    /// blob and both ways it is marked as a directory kept the last piece only.
    #[test]
    fn a_blob_listing_joins_values_split_by_a_reference() {
        let xml = "<EnumerationResults><Blobs>\
            <Blob><Name>notes.txt</Name>\
            <Properties><Content-Length>1&#50;3</Content-Length></Properties></Blob>\
            <Blob><Name>typed</Name><Properties><Content-Length>0</Content-Length>\
            <ResourceType>direct&#111;ry</ResourceType></Properties></Blob>\
            <Blob><Name>stub</Name><Properties><Content-Length>0</Content-Length></Properties>\
            <Metadata><hdi_isfolder>tr&#117;e</hdi_isfolder></Metadata></Blob>\
            </Blobs></EnumerationResults>";
        let (items, _) = AzureProvider::parse_blob_list(xml, "").unwrap();
        let rows: Vec<(&str, u64, bool)> = items
            .iter()
            .map(|item| (item.name.as_str(), item.size, item.is_prefix))
            .collect();
        assert_eq!(
            rows,
            [
                ("notes.txt", 123, false),
                ("typed", 0, true),
                ("stub", 0, true)
            ]
        );
    }

    /// The same in the list of deleted blobs: a mark that lost a piece hid the
    /// blob from the trash.
    #[tokio::test]
    async fn the_deleted_blobs_join_values_split_by_a_reference() {
        let app = axum::Router::new().fallback(|| async {
            "<EnumerationResults><Blobs>\
             <Blob><Name>gone.txt</Name><Deleted>tr&#117;e</Deleted>\
             <Properties><Content-Length>1&#50;3</Content-Length></Properties></Blob>\
             <Blob><Name>here.txt</Name><Deleted>false</Deleted>\
             <Properties><Content-Length>4</Content-Length></Properties></Blob>\
             </Blobs><NextMarker/></EnumerationResults>"
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let deleted = provider.list_deleted_blobs().await;
        server.abort();
        let rows: Vec<(String, u64)> = deleted
            .unwrap()
            .into_iter()
            .map(|entry| (entry.path, entry.size))
            .collect();
        assert_eq!(rows, [("gone.txt".to_string(), 123)]);
    }

    /// Azure metadata keys are ASCII names and may themselves be `Metadata`
    /// or `Name`. The inner `</Metadata>` must not close the container, or
    /// the next key is parsed as a blob field and appended to the name.
    #[test]
    fn parse_blob_list_metadata_key_named_metadata_does_not_rename_blob() {
        let xml = "<EnumerationResults><Blobs><Blob><Name>notes.txt</Name>\
            <Properties><Content-Length>4</Content-Length></Properties>\
            <Metadata><Metadata>project</Metadata><Name>backup</Name></Metadata>\
            </Blob></Blobs></EnumerationResults>";
        let (items, _) = AzureProvider::parse_blob_list(xml, "").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "notes.txt");
        assert_eq!(items[0].size, 4);
        assert!(!items[0].is_prefix);
    }

    /// The same homonym must not hide a later `hdi_isfolder` key, or a
    /// directory stub is listed as a file.
    #[test]
    fn parse_blob_list_metadata_key_named_metadata_keeps_hdi_isfolder() {
        let xml = "<EnumerationResults><Blobs><Blob><Name>empty-dir</Name>\
            <Properties><Content-Length>0</Content-Length></Properties>\
            <Metadata><Metadata>project</Metadata><hdi_isfolder>true</hdi_isfolder></Metadata>\
            </Blob></Blobs></EnumerationResults>";
        let (items, _) = AzureProvider::parse_blob_list(xml, "").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "empty-dir");
        assert!(items[0].is_prefix);
    }

    /// A metadata key named `Name` was already isolated. Keep that guard
    /// beside the homonym cases.
    #[test]
    fn parse_blob_list_metadata_key_named_name_stays_isolated() {
        let xml = "<EnumerationResults><Blobs><Blob><Name>notes.txt</Name>\
            <Properties><Content-Length>4</Content-Length></Properties>\
            <Metadata><Name>backup</Name></Metadata>\
            </Blob></Blobs></EnumerationResults>";
        let (items, _) = AzureProvider::parse_blob_list(xml, "").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "notes.txt");
        assert!(!items[0].is_prefix);
    }

    /// Directory names are indexed, so distinct directories stay in order and
    /// a repeated directory merges date and size into the first entry. A file
    /// that shares the display name is not indexed and stays a second entry.
    #[test]
    fn parse_blob_list_directory_index_keeps_order_and_merges_once() {
        let xml = r#"<?xml version="1.0"?>
<EnumerationResults>
  <Blobs>
    <BlobPrefix><Name>a/</Name></BlobPrefix>
    <BlobPrefix><Name>b/</Name></BlobPrefix>
    <BlobPrefix><Name>c/</Name></BlobPrefix>
    <Blob>
      <Name>b</Name>
      <Properties>
        <Last-Modified>Mon, 01 Jan 2026 12:00:00 GMT</Last-Modified>
        <Content-Length>9</Content-Length>
        <ResourceType>directory</ResourceType>
      </Properties>
    </Blob>
    <Blob>
      <Name>b</Name>
      <Properties>
        <Content-Length>8</Content-Length>
        <ResourceType>file</ResourceType>
      </Properties>
    </Blob>
  </Blobs>
</EnumerationResults>"#;
        let (items, _) = AzureProvider::parse_blob_list(xml, "").unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| (item.name.as_str(), item.is_prefix, item.size))
                .collect::<Vec<_>>(),
            vec![
                ("a", true, 0),
                ("b", true, 9),
                ("c", true, 0),
                ("b", false, 8),
            ]
        );
        assert_eq!(
            items[1].last_modified.as_deref(),
            Some("Mon, 01 Jan 2026 12:00:00 GMT")
        );
    }

    /// The listing request asks for metadata once per page. `list` and `stat`
    /// then agree on an HNS directory, a flat `hdi_isfolder` stub, a
    /// zero-byte file and a normal file. The directory blob and its
    /// `BlobPrefix` arrive on different pages and stay one entry. No HEAD
    /// is issued while listing.
    #[tokio::test]
    async fn list_agrees_with_stat_for_hns_directory_stub_and_zero_byte_file() {
        use std::sync::{Arc, Mutex};
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&log);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    seen.lock()
                        .unwrap()
                        .push(format!("{method} {path}?{query}"));
                    if method == "GET" && path == "/mycontainer" {
                        let body = if query.contains("marker=") {
                            "<EnumerationResults><Blobs>\
                                <BlobPrefix><Name>empty-dir/</Name></BlobPrefix>\
                                <Blob><Name>zero.bin</Name><Properties>\
                                <Content-Length>0</Content-Length>\
                                <ResourceType>file</ResourceType></Properties></Blob>\
                                <Blob><Name>stub</Name><Properties>\
                                <Content-Length>0</Content-Length></Properties>\
                                <Metadata><hdi_isfolder>true</hdi_isfolder></Metadata></Blob>\
                                <Blob><Name>notes.txt</Name><Properties>\
                                <Content-Length>4</Content-Length>\
                                <ResourceType>file</ResourceType></Properties></Blob>\
                                </Blobs></EnumerationResults>"
                        } else {
                            "<EnumerationResults><Blobs>\
                                <Blob><Name>empty-dir</Name><Properties>\
                                <Last-Modified>Mon, 01 Jan 2026 12:00:00 GMT</Last-Modified>\
                                <Content-Length>0</Content-Length>\
                                <ResourceType>directory</ResourceType></Properties></Blob>\
                                </Blobs><NextMarker>page-2</NextMarker></EnumerationResults>"
                        };
                        return axum::response::Response::builder()
                            .status(200)
                            .body(axum::body::Body::from(body))
                            .unwrap();
                    }
                    if method == "HEAD" {
                        let mut response = axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "application/octet-stream");
                        let len = if path.ends_with("/notes.txt") {
                            "4"
                        } else {
                            "0"
                        };
                        response = response.header("content-length", len);
                        if path.ends_with("/empty-dir") {
                            response = response.header("x-ms-resource-type", "Directory");
                        } else if path.ends_with("/zero.bin") || path.ends_with("/notes.txt") {
                            response = response.header("x-ms-resource-type", "file");
                        } else if path.ends_with("/stub") {
                            response = response.header("x-ms-meta-hdi_isfolder", "true");
                        }
                        return response.body(axum::body::Body::empty()).unwrap();
                    }
                    axum::response::Response::builder()
                        .status(404)
                        .body(axum::body::Body::empty())
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut config = test_config();
        config.endpoint = Some(format!("http://{addr}"));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;

        let entries = provider.list("/").await.expect("list");
        let during_list = log.lock().unwrap().clone();
        let gets: Vec<&String> = during_list
            .iter()
            .filter(|line| line.starts_with("GET "))
            .collect();
        assert_eq!(gets.len(), 2, "one request per page: {gets:?}");
        assert!(
            gets.iter()
                .all(|line| line.contains("include=metadata") && line.contains("delimiter=/")),
            "{gets:?}"
        );
        assert!(
            during_list.iter().all(|line| !line.starts_with("HEAD ")),
            "listing must classify from the page, not a HEAD per blob: {during_list:?}"
        );

        let entry = |name: &str| -> &RemoteEntry {
            let mut found = entries.iter().filter(|item| item.name == name);
            let item = found.next().unwrap_or_else(|| panic!("missing {name}"));
            assert!(found.next().is_none(), "duplicate {name} in {entries:?}");
            item
        };
        assert!(entry("empty-dir").is_dir);
        assert_eq!(
            entry("empty-dir").modified.as_deref(),
            Some("Mon, 01 Jan 2026 12:00:00 GMT")
        );
        assert!(!entry("zero.bin").is_dir);
        assert_eq!(entry("zero.bin").size, 0);
        assert!(entry("stub").is_dir);
        assert!(!entry("notes.txt").is_dir);
        assert_eq!(entry("notes.txt").size, 4);

        for name in ["empty-dir", "zero.bin", "stub", "notes.txt"] {
            let stat = provider
                .stat(&format!("/{name}"))
                .await
                .unwrap_or_else(|err| panic!("stat {name}: {err}"));
            assert_eq!(entry(name).is_dir, stat.is_dir, "{name}");
        }
    }

    /// AZURE-LIST-1 regression: a nested listing must strip the prefix the
    /// REQUEST carried, not the provider's `current_prefix`. Every one-shot
    /// `ls /a/b` (CLI, MCP, sync's remote scan, the first GUI call after
    /// connect) runs with `current_prefix` still empty; stripping that instead
    /// left each blob name as a full path, the `!relative.contains('/')` depth
    /// filter dropped all of them, and the directory came back EMPTY even
    /// though `stat` on the very same blob succeeded. A `sync --delete`
    /// against such a directory then planned `delete_local` for every local
    /// file, i.e. data loss on files that do exist remotely.
    #[test]
    fn parse_blob_list_nested_listing_ignores_current_prefix() {
        let mut p = test_provider();
        p.current_prefix = String::new(); // one-shot listing: never cd'd

        let xml = r#"<?xml version="1.0"?>
<EnumerationResults>
  <Blobs>
    <Blob>
      <Name>backup/2026/report.pdf</Name>
      <Properties>
        <Content-Length>512</Content-Length>
      </Properties>
    </Blob>
    <BlobPrefix>
      <Name>backup/2026/raw/</Name>
    </BlobPrefix>
  </Blobs>
</EnumerationResults>"#;

        // What `list("/backup/2026")` now passes down: the prefix it queried.
        let (items, _) = AzureProvider::parse_blob_list(xml, "backup/2026/").unwrap();
        assert_eq!(items.len(), 2, "nested blobs must not be swallowed");

        let file = items.iter().find(|i| !i.is_prefix).unwrap();
        assert_eq!(file.name, "report.pdf");
        assert_eq!(file.size, 512);

        let dir = items.iter().find(|i| i.is_prefix).unwrap();
        assert_eq!(dir.name, "raw");

        // The old behaviour, reproduced: stripping the (empty) current_prefix
        // leaves full paths, so the depth filter eats the file and the
        // directory keeps a bogus multi-segment name.
        let (broken, _) = AzureProvider::parse_blob_list(xml, &p.current_prefix).unwrap();
        assert!(
            !broken.iter().any(|i| !i.is_prefix),
            "regression guard: this is exactly the empty-directory bug"
        );
    }

    /// CodeRabbit on #1752: a listing that is cut off or malformed is an error,
    /// never a page with fewer blobs, wherever it breaks.
    #[test]
    fn a_listing_that_is_not_whole_is_an_error() {
        let whole = "<EnumerationResults><Blobs><Blob><Name>d/a.txt</Name></Blob></Blobs><NextMarker/></EnumerationResults>";
        assert_eq!(
            AzureProvider::parse_blob_list(whole, "d/").unwrap().0.len(),
            1
        );
        for broken in [
            "not xml at all <<<",
            "",
            &whole[..whole.len() - 1],
            &whole[..whole.find("</Blobs>").unwrap()],
            &whole[..whole.find("<NextMarker").unwrap()],
            &whole.replace("</Blobs>", "</Blob>"),
        ] {
            let outcome = AzureProvider::parse_blob_list(broken, "d/");
            assert!(
                matches!(outcome, Err(ProviderError::ParseError(_))),
                "{broken}"
            );
        }
    }

    /// CodeRabbit on #1752: the error of a page that cannot be read does not
    /// repeat the page, which can hold the session signature.
    #[tokio::test]
    async fn a_listing_error_does_not_repeat_the_session_signature() {
        use crate::providers::copy_stop::fixture;
        let (base, seen) =
            fixture::serve(|_, _| fixture::reply(200, "<EnumerationResults></REFLECT1234>")).await;
        let mut config = test_config();
        config.endpoint = Some(base);
        config.sas_token = Some(secrecy::SecretString::from("sig=REFLECT1234".to_string()));
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        let error = provider.list("/").await.expect_err("not a listing");
        assert!(matches!(error, ProviderError::ParseError(_)), "{error:?}");
        assert!(!error.to_string().contains("REFLECT1234"), "{error}");
        assert_eq!(seen.count("REFLECT1234"), 1, "sent with the signature");
    }

    #[test]
    fn a_blob_listing_requires_one_enumeration() {
        let complete = |xml: &str| {
            let mut reader = quick_xml::Reader::from_str(xml);
            let mut page = ListingCompleteness::default();
            loop {
                let event = reader.read_event();
                if page.see(&event).is_err() {
                    return false;
                }
                if matches!(event, Ok(Event::Eof)) {
                    return true;
                }
            }
        };
        assert!(!complete("<html><body>Sign in</body></html>"));
        assert!(!complete("<Error/>"));
        assert!(!complete("<EnumerationResults/>"));
        assert!(!complete(
            "<EnumerationResults><Other><Blobs/></Other></EnumerationResults>"
        ));
        assert!(!complete("<EnumerationResults/><EnumerationResults/>"));
        assert!(complete(
            "<EnumerationResults><Blobs/></EnumerationResults>"
        ));
    }

    /// The list of deleted blobs is whole or an error, on every page: a list
    /// cut short would show fewer blobs to restore as if there were no others.
    #[tokio::test]
    async fn a_deleted_blob_list_that_is_not_whole_is_an_error() {
        use crate::providers::copy_stop::fixture;
        async fn outcome(
            answer: impl Fn(&str) -> axum::response::Response + Send + Sync + 'static,
        ) -> Result<Vec<String>, ProviderError> {
            let (base, _) = fixture::serve(move |request, _| answer(request)).await;
            let mut config = test_config();
            config.endpoint = Some(base);
            config.sas_token = Some(secrecy::SecretString::from("sig=REFLECT1234".to_string()));
            let mut provider = AzureProvider::new(config);
            provider.connected = true;
            let listed = provider.list_deleted_blobs().await?;
            Ok(listed.into_iter().map(|entry| entry.path).collect())
        }
        const FIRST: &str = "<EnumerationResults><Blobs><Blob><Name>d/a.txt</Name><Deleted>true</Deleted></Blob></Blobs><NextMarker>m2</NextMarker></EnumerationResults>";
        const LAST: &str = "<EnumerationResults><Blobs><Blob><Name>d/b.txt</Name><Deleted>true</Deleted></Blob><Blob><Name>d/live.txt</Name></Blob></Blobs><NextMarker/></EnumerationResults>";
        let two_pages = |last: String| {
            move |request: &str| {
                let second = request.contains("marker=m2");
                fixture::reply(
                    200,
                    if second {
                        last.clone()
                    } else {
                        FIRST.to_string()
                    },
                )
            }
        };
        assert_eq!(
            outcome(two_pages(LAST.to_string())).await.unwrap(),
            ["d/a.txt", "d/b.txt"]
        );
        for broken in [
            "",
            "not xml at all <<<",
            &LAST[..LAST.len() - 1],
            &LAST[..LAST.find("<Blob><Name>d/live").unwrap()],
            &LAST[..LAST.find("<NextMarker").unwrap()],
            "<Error><Code>REFLECT1234</Code></Error>",
            "<EnumerationResults></REFLECT1234>",
        ] {
            let error = outcome(two_pages(broken.to_string()))
                .await
                .expect_err(broken);
            assert!(matches!(error, ProviderError::ParseError(_)), "{error:?}");
            assert!(!error.to_string().contains("REFLECT1234"), "{error}");
        }
        let error = outcome(|_| {
            // Half a page is sent, then the connection breaks.
            let parts = futures_util::stream::unfold(0, |sent| async move {
                if sent == 0 {
                    let half = axum::body::Bytes::from_static(b"<EnumerationResults><Blobs>");
                    return Some((Ok(half), 1));
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                Some((Err(std::io::Error::other("cut")), 2))
            });
            axum::response::Response::new(axum::body::Body::from_stream(parts))
        })
        .await
        .expect_err("half a page");
        assert!(matches!(error, ProviderError::ParseError(_)), "{error:?}");
        assert!(!error.to_string().contains("REFLECT1234"), "{error}");
    }

    /// CR-536 regression: a whitespace-ONLY Text fragment is indentation
    /// only when no <Name> element is open. Between two entity refs
    /// (`a&amp; &amp;b.txt`) or at an element edge (` &amp;x.txt`) it is
    /// part of the blob name and must survive; pretty-print indentation
    /// between elements must still be ignored.
    #[test]
    fn parse_blob_list_preserves_whitespace_only_fragments_around_entities() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<EnumerationResults>
  <Blobs>
    <Blob>
      <Name>a&amp; &amp;b.txt</Name>
      <Properties>
        <Content-Length>3</Content-Length>
      </Properties>
    </Blob>
    <Blob>
      <Name> &amp;x.txt</Name>
      <Properties>
        <Content-Length>4</Content-Length>
      </Properties>
    </Blob>
  </Blobs>
</EnumerationResults>"#;

        let (items, marker) = AzureProvider::parse_blob_list(xml, "").unwrap();
        assert_eq!(marker, None);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "a& &b.txt");
        assert_eq!(items[0].size, 3);
        assert_eq!(items[1].name, " &x.txt");
    }

    /// The tier arrives over IPC: only the four Azure names pass.
    #[tokio::test]
    async fn blob_tier_is_allow_listed() {
        let p = test_provider();
        // A well-formed header value that is not a block blob access tier.
        let r = p.set_blob_tier("/b.txt", "P30").await;
        assert!(matches!(r, Err(ProviderError::InvalidConfig(_))), "{r:?}");
        assert_eq!(AZURE_ACCESS_TIERS, ["Hot", "Cool", "Cold", "Archive"]);
    }

    /// A Stop while a refused status read waits to be sent again ends the
    /// copy as one the service goes on with.
    #[tokio::test]
    async fn a_stop_during_a_refused_poll_says_the_service_goes_on() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|_, _| fixture::reply(429, "")).await;
        let mut config = test_config();
        config.endpoint = Some(base.clone());
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        seen.stop_on(Some("HEAD"));
        let url = format!("{base}/mycontainer/e.txt");
        let poll = provider.poll_copy_status(&url, "C1", seen.as_ref());
        let outcome = stoppable(seen.as_ref(), poll).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.count("HEAD"), 1);
        assert_eq!(seen.continues.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Blocks sent in parallel go out on tasks of their own. A Stop while a
    /// refused one waits to be sent again reaches it: the block is not sent
    /// again and the list that would publish the blob is not sent.
    #[tokio::test]
    async fn a_stop_during_a_refused_block_publishes_nothing() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"contents").unwrap();
        let path = file.path().to_str().unwrap();
        let (base, seen) = fixture::serve(|request, nth| {
            let refused = request.contains("comp=block&") && nth == 1;
            fixture::reply(if refused { 429 } else { 201 }, "")
        })
        .await;
        let url = format!("{base}/mycontainer/big.bin");
        let mut config = test_config();
        config.endpoint = Some(base);
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        provider.set_upload_concurrency(2);
        for (stop_on, blocks, lists) in [(None, 2, 1), (Some("comp=block&"), 1, 0)] {
            seen.stop_on(stop_on);
            let upload = provider.upload_blocks(path, &url, 8, None);
            let outcome = stoppable(seen.as_ref(), upload).await;
            assert_eq!(seen.count("comp=block&"), blocks, "{outcome:?}");
            assert_eq!(seen.count("comp=blocklist"), lists, "{outcome:?}");
            assert_eq!(outcome.is_ok(), stop_on.is_none(), "{outcome:?}");
            assert_eq!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                stop_on.is_some(),
                "{outcome:?}"
            );
        }
    }

    /// A Stop while a refused folder marker waits to be written again ends the
    /// folder copy as stopped, and the marker is not sent again.
    #[tokio::test]
    async fn a_stop_during_a_refused_marker_is_a_stop() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, _| {
            if request.starts_with("PUT") {
                return fixture::reply(429, "");
            }
            if !request.starts_with("GET") {
                return fixture::reply(404, "");
            }
            let source = request.replace("%2F", "/").contains("prefix=d/");
            fixture::reply(
                200,
                if source {
                    "<EnumerationResults><Blobs><Blob><Name>d/a.txt</Name><Properties><Content-Length>4</Content-Length></Properties></Blob></Blobs></EnumerationResults>"
                } else {
                    "<EnumerationResults><Blobs></Blobs></EnumerationResults>"
                },
            )
        })
        .await;
        let mut config = test_config();
        config.endpoint = Some(base);
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        seen.stop_on(Some("PUT"));
        let copy = provider.server_side_copy_observed("/d", "/e", seen.as_ref());
        let outcome = stoppable(seen.as_ref(), copy).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.count("PUT"), 1);
    }

    /// An uploaded blob still gets its access tier after a Stop, also when
    /// that request is refused at first.
    #[tokio::test]
    async fn a_stop_after_an_upload_still_sets_the_tier() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, nth| {
            let refused = request.contains("comp=tier") && nth == 1;
            fixture::reply(
                match (refused, request.contains("comp=tier")) {
                    (true, _) => 429,
                    (_, true) => 200,
                    _ => 201,
                },
                "",
            )
        })
        .await;
        let mut config = test_config();
        config.endpoint = Some(base);
        let mut provider = AzureProvider::new(config);
        provider.connected = true;
        provider.set_access_tier(Some("Cool".into()));
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), b"x").unwrap();
        seen.stop_on(Some("comp=tier"));
        let upload = provider.upload(local.path().to_str().unwrap(), "/f.txt", None);
        stoppable(seen.as_ref(), upload).await.expect("uploaded");
        assert_eq!(seen.count("comp=tier"), 2);
    }
}

#[cfg(test)]
mod recorded_enumeration_fixture {
    use super::AzureProvider;

    #[test]
    fn parses_recorded_enumeration() {
        let xml = include_str!("fixtures/quickxml/azure-enumeration.xml");
        let (items, marker) = AzureProvider::parse_blob_list(xml, "").unwrap();
        assert_eq!(marker.as_deref(), Some("2!ABC"));
        let dir = items.iter().find(|i| i.name == "reports").expect("prefix");
        assert!(dir.is_prefix);
        let readme = items
            .iter()
            .find(|i| i.name == "readme.txt")
            .expect("readme");
        assert!(!readme.is_prefix);
        assert_eq!(readme.size, 1234);
        assert_eq!(
            readme.last_modified.as_deref(),
            Some("Mon, 01 Jan 2026 12:00:00 GMT")
        );
        let escaped = items.iter().find(|i| i.name == "a&b.txt").expect("entity");
        assert_eq!(escaped.size, 4);
    }
}
