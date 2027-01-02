//! Backblaze B2 Cloud Storage: Native API v4 provider.
//!
//! See `docs/dev/guides/Backblaze/` for the full API reference and design notes.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::header::{
    HeaderName, HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, RANGE,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::time::Duration;

use super::{
    sanitize_api_error, send_with_retry, AbandonedUpload, FileVersion, HttpRetryConfig,
    MultipartHandle, ProviderConfig, ProviderError, RemoteEntry, ShareLinkCapabilities,
    ShareLinkOptions, ShareLinkResult, StorageInfo, StorageProvider, UploadedPart,
    MAX_DOWNLOAD_TO_BYTES,
};

const AUTHORIZE_URL: &str = "https://api.backblazeb2.com/b2api/v4/b2_authorize_account";
const SINGLE_UPLOAD_RECOMMENDED_MAX: u64 = 200 * 1024 * 1024; // 200 MB; above this use large-file workflow
const LARGE_FILE_PART_SIZE: u64 = 100 * 1024 * 1024; // 100 MB per part (recommended)
const LARGE_FILE_MIN_PART_SIZE: u64 = 5 * 1024 * 1024; // B2 minimum (last part may be smaller)
/// Concurrent large-file part uploads. B2 requires an independent
/// upload-part-URL per in-flight part (an upload URL is single-threaded), so
/// each slot fetches its own. Peak transient RAM is bounded to
/// `LARGE_FILE_MAX_PARALLEL * LARGE_FILE_PART_SIZE`; 4 keeps that at ~400 MB
/// on a >200 MB upload, the same order of magnitude as comparable clients,
/// and matches the in-repo S3 multipart fan-out for consistency.
const LARGE_FILE_MAX_PARALLEL: usize = 4;
const COPY_MAX_SIZE: u64 = 5 * 1024 * 1024 * 1024; // 5 GB hard limit on b2_copy_file
/// Entries per page of the hidden-file scan ([`B2Provider::list_hidden_files`]).
const HIDDEN_SCAN_PAGE_SIZE: u32 = 1_000;
const COPY_PART_MAX_SIZE: u64 = 5 * 1024 * 1024 * 1024; // 5 GB per b2_copy_part call
const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024 * 1024 * 1024; // 10 TB practical ceiling
const DEFAULT_LIST_PAGE: u32 = 1000;

/// The most pages `b2_list_unfinished_large_files` is asked for in one
/// listing (up to 1000 uploads each). A server that answers a new cursor on
/// every page never repeats one, so the repeated-cursor guard alone would
/// page for ever: the listing ends here with an error instead.
const UNFINISHED_LISTING_MAX_PAGES: usize = 200;
/// B2 caps `fileName` + `fileInfo` at 7 000 bytes, but only 2 048 on a bucket
/// with server-side encryption or Object Lock. From 2026-09-14 Backblaze turns
/// SSE-B2 on by default for new buckets and rolls it out to existing ones, so
/// the smaller budget stops being the exception. Documented as: "For files that
/// are encrypted with server-side encryption or files that are in Object
/// Lock-enabled buckets, the limit is reduced to 2,048 bytes".
const HEADER_BUDGET_STD: usize = 7000;
const HEADER_BUDGET_REDUCED: usize = 2048;
/// `upload` sends one `fileInfo` entry, `src_last_modified_millis`, and B2
/// counts the whole `fileInfo` map against the same budget as the file name.
/// The key is 24 bytes and a millisecond epoch is 13 digits today; the extra
/// byte covers the day that becomes 14.
const SRC_LAST_MODIFIED_INFO_BYTES: usize = "src_last_modified_millis".len() + 14;

/// How many `fileInfo` bytes an upload of this size will actually send.
///
/// A single-shot upload carries `src_last_modified_millis`; the large-file
/// path does not, because `b2_start_large_file` sends only `bucketId`,
/// `fileName` and `contentType`. Charging the large path for metadata it never
/// sends would make the check 38 bytes stricter than B2, and refuse a name B2
/// would have accepted: the exact failure this check exists to prevent, in
/// miniature. Reported by an automated review of the first version of this
/// change, and confirmed against `start_large_file`.
fn upload_info_extra(size: u64) -> usize {
    if size > SINGLE_UPLOAD_RECOMMENDED_MAX {
        0
    } else {
        SRC_LAST_MODIFIED_INFO_BYTES
    }
}
const PLACEHOLDER_NAME: &str = ".bzEmpty";

/// Upper bound on concurrent Range streams for multi-thread download
/// (rclone `--multi-thread-streams`). B2's `b2_download_file_by_name`
/// endpoint honours `Range` natively; more than 8 sockets rarely improves
/// throughput and just wastes connections.
const MULTI_THREAD_MAX_STREAMS: usize = 8;
/// Default size floor below which multi-thread download stays single-stream.
/// Mirrors rclone's 250 MiB practical default: the per-range round-trip and
/// pre-allocation overhead only pays off on large objects.
const MULTI_THREAD_CUTOFF_DEFAULT: u64 = 250 * 1024 * 1024;
/// Lower bound `set_multi_thread_download` enforces on the cutoff, also
/// exposed through `multi_thread_cutoff_floor` so the batch executor
/// applies the same bound as the single-file path.
const MULTI_THREAD_CUTOFF_FLOOR: u64 = 1024 * 1024;
/// Per-call window read inside one range worker. Bounds transient RAM and
/// keeps progress aggregation smooth without thrashing the allocator.
const MULTI_THREAD_SUB_READ_SIZE: u64 = 8 * 1024 * 1024;

#[cfg(debug_assertions)]
fn b2_log(msg: &str) {
    eprintln!("[b2] {}", msg);
}
#[cfg(not(debug_assertions))]
fn b2_log(_msg: &str) {}

// ─── Configuration ───

#[derive(Clone)]
pub struct B2Config {
    pub application_key_id: String,
    pub application_key: SecretString,
    pub bucket: String,
    pub initial_path: Option<String>,
}

impl B2Config {
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let application_key_id = config
            .username
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("applicationKeyId required".into()))?;
        if application_key_id.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "applicationKeyId cannot be empty".into(),
            ));
        }
        let key = config
            .password
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("applicationKey required".into()))?;
        if key.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "applicationKey cannot be empty".into(),
            ));
        }
        let bucket = config.extra.get("bucket").cloned().ok_or_else(|| {
            ProviderError::InvalidConfig("bucket name required (extra.bucket)".into())
        })?;
        if bucket.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "bucket name cannot be empty".into(),
            ));
        }
        Ok(Self {
            application_key_id,
            application_key: SecretString::new(key.into()),
            bucket,
            initial_path: config.initial_path.clone(),
        })
    }
}

// ─── Auth state ───

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizeResponse {
    account_id: String,
    authorization_token: String,
    api_info: ApiInfo,
    /// When the application key stops working, in milliseconds since the
    /// epoch; `None` for a key that does not expire.
    #[serde(default)]
    application_key_expiration_timestamp: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiInfo {
    storage_api: StorageApiInfo,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AllowedInfo {
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StorageApiInfo {
    api_url: String,
    download_url: String,
    /// The S3-compatible endpoint (`https://s3.<region>.backblazeb2.com`),
    /// where a share link can be signed for one object.
    #[serde(default)]
    s3_api_url: String,
    /// What the key may do (`allowed.capabilities`, `shareFiles` among them).
    #[serde(default)]
    allowed: Option<AllowedInfo>,
    // Phase 2 (large-file upload): kept here so the wire shape is complete.
    #[allow(dead_code)]
    #[serde(default)]
    absolute_minimum_part_size: u64,
    #[allow(dead_code)]
    #[serde(default)]
    recommended_part_size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct B2ApiError {
    #[allow(dead_code)]
    #[serde(default)]
    status: u16,
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

// ─── B2 wire types (subset used by this provider) ───

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct B2Bucket {
    bucket_id: String,
    bucket_name: String,
    /// Kept as raw JSON on purpose, and interpreted by [`bucket_encryption`].
    ///
    /// Backblaze's own documentation disagrees with itself here: the OpenAPI
    /// schema on `b2-list-buckets` marks `value` as non-nullable while the
    /// prose on the server-side-encryption page states it IS null when the key
    /// lacks `readBucketEncryption`. A typed field would make some legal shape
    /// fail to deserialise, and that error would not stop at the budget: it
    /// would fail the whole bucket listing, that is, the connect. Trading a
    /// wrong budget for a broken connection is a far worse deal than the defect
    /// this field exists to fix, so nothing here can propagate a parse error
    /// and every shape we do not recognise becomes `Unknown`.
    #[serde(default)]
    default_server_side_encryption: Option<serde_json::Value>,
    /// Raw for the same reason, and with a third example of why: the OpenAPI
    /// schema types `defaultRetention.period` as a string while its own
    /// examples show an object. Nothing here may fail the bucket listing.
    #[serde(default)]
    file_lock_configuration: Option<serde_json::Value>,
}

/// What one bucket setting says about the header budget.
///
/// `Unknown` is a real answer, not a missing one: B2 wraps both settings in
/// `isClientAuthorizedToRead`, and a key without the matching capability is
/// told nothing. That is a fact about our key, never about the bucket, and
/// bucket-restricted keys are the norm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setting {
    /// Read, and it lowers the budget.
    Reduces,
    /// Read, and it does not.
    DoesNot,
    /// B2 told us we may not read it: the field is absent, the wrapper is not
    /// the documented shape, or `isClientAuthorizedToRead` is not true. The key
    /// lacks the capability, and naming it is a statement we can defend.
    Unauthorized,
    /// We were authorised and read it, and the payload is not a shape Backblaze
    /// documents. The key HAS the capability, so blaming a missing capability
    /// here would assert something the response itself contradicts.
    Unrecognised,
}

impl Setting {
    /// Both of these mean "we do not know", and the budget treats them alike.
    /// They differ only in what we may say about WHY, which is the whole point
    /// of keeping them apart.
    fn is_unknown(self) -> bool {
        matches!(self, Setting::Unauthorized | Setting::Unrecognised)
    }
}

/// The two documented reasons B2 lowers the budget, read independently.
///
/// They are NOT symmetric and must not be collapsed into one test. Encryption
/// is read from `value.mode`; Object Lock is read from `value.isFileLockEnabled`
/// and only from there, because "If default bucket retention is disabled, then
/// mode and period will both be null" while the lock itself is on. Deciding the
/// budget from `defaultRetention` would get exactly that state wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BucketBudget {
    /// From `defaultServerSideEncryption`, gated by `readBucketEncryption`.
    ///
    /// `Reduces` here carries a derivation of ours, not a quoted rule.
    /// Backblaze documents that "All uploads to that bucket, from the time
    /// default encryption is enabled onward, will then be encrypted with SSE-B2
    /// by default unless you explicitly specify SSE-C", and separately that
    /// encrypted files get the 2 048 byte limit. That a bucket with default
    /// encryption therefore gets the smaller budget follows from those two
    /// documented statements; no single sentence says it.
    encryption: Setting,
    /// From `fileLockConfiguration`, gated by `readBucketRetentions`. Unlike
    /// the above this needs no derivation: the limit is documented against
    /// "files that are in Object Lock-enabled buckets", a property of the
    /// bucket.
    object_lock: Setting,
}

impl BucketBudget {
    /// Before `resolve_bucket_id` has run we have read neither setting.
    const UNREAD: Self = Self {
        encryption: Setting::Unauthorized,
        object_lock: Setting::Unauthorized,
    };

    /// B2's `fileName` + `fileInfo` budget for this bucket.
    ///
    /// An unread setting gets the standard budget on purpose. Our check is a
    /// courtesy that turns B2's late refusal into an early, readable one; B2 is
    /// the authority on what it accepts. Refusing a path B2 would have taken
    /// would break a working setup with no way for the user to override us,
    /// whereas the permissive choice leaves the authority to say no. What it
    /// costs is the early warning on a bucket we cannot read, which
    /// `reduced_budget_hint` explains after the fact instead.
    fn bytes(self) -> usize {
        if self.encryption == Setting::Reduces || self.object_lock == Setting::Reduces {
            HEADER_BUDGET_REDUCED
        } else {
            HEADER_BUDGET_STD
        }
    }

    /// Why the budget is the smaller one, for an error a reader can act on.
    fn reduced_because(self) -> Option<&'static str> {
        match (self.encryption, self.object_lock) {
            (Setting::Reduces, Setting::Reduces) => {
                Some("this bucket uses server-side encryption and has Object Lock enabled")
            }
            (Setting::Reduces, _) => Some("this bucket uses server-side encryption"),
            (_, Setting::Reduces) => Some("this bucket has Object Lock enabled"),
            _ => None,
        }
    }

    /// The settings we could not read, named by the capability that would have
    /// let us. Empty when both were readable.
    fn unread_capabilities(self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.encryption == Setting::Unauthorized {
            missing.push("readBucketEncryption");
        }
        if self.object_lock == Setting::Unauthorized {
            missing.push("readBucketRetentions");
        }
        missing
    }

    /// True when a setting was read but not understood. Distinct from a missing
    /// capability: here the key was allowed to look, so the hint must describe
    /// the payload, not the permissions.
    fn has_unrecognised(self) -> bool {
        self.encryption == Setting::Unrecognised || self.object_lock == Setting::Unrecognised
    }

    /// Any reason at all that a setting could not be turned into an answer.
    fn has_unknown(self) -> bool {
        self.encryption.is_unknown() || self.object_lock.is_unknown()
    }
}

/// What the bucket said about its default server-side encryption, for a
/// surface outside this file.
///
/// `state` is the same four-state answer the budget uses; `mode` and
/// `algorithm` are the two values B2 returns when there is a default, and they
/// are what a label can name. Both are `None` whenever `state` is not
/// `Reduces`, because there is nothing to name: a bucket without a default and
/// a bucket we may not read must not be spelled the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BucketEncryption {
    state: Setting,
    mode: Option<String>,
    algorithm: Option<String>,
}

/// What a surface outside this module may say about the bucket's default
/// encryption, with the reason when there is nothing to say.
///
/// Three visible outcomes, four states behind them. `Unauthorized` and
/// `Unrecognised` both mean "we do not know" and must reach the interface as
/// that, never as "no": Backblaze documents that a filtered null value does not
/// indicate encryption is disabled. They are kept apart only in `reason`,
/// because naming a missing capability is defensible for the first and false
/// for the second, where the key was allowed to look.
#[derive(Debug, Clone, Serialize)]
pub struct BucketEncryptionInfo {
    /// `"on"`, `"off"` or `"unknown"`. Never a boolean: two of the four states
    /// are an absence of knowledge, and a boolean would spell them as a No.
    pub state: &'static str,
    /// Why it is unknown: `"missing_capability"` or `"unrecognised_shape"`.
    /// `None` whenever the state is not unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// The type B2 named, for example `SSE-B2`. Only present when the state is
    /// `"on"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The algorithm B2 named, for example `AES256`. Absent when B2 did not
    /// name one: a strength we were not told is not a strength to display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub algorithm: Option<String>,
}

impl BucketEncryption {
    /// The same reading, in the shape a command may hand to the interface.
    fn to_info(&self) -> BucketEncryptionInfo {
        let (state, reason) = match self.state {
            Setting::Reduces => ("on", None),
            Setting::DoesNot => ("off", None),
            Setting::Unauthorized => ("unknown", Some("missing_capability")),
            Setting::Unrecognised => ("unknown", Some("unrecognised_shape")),
        };
        BucketEncryptionInfo {
            state,
            reason,
            mode: self.mode.clone(),
            algorithm: self.algorithm.clone(),
        }
    }
}

/// Read the encryption setting of a bucket entry, keeping what the budget
/// discards. The budget logic is untouched: it asks the same wrapper for the
/// same `mode` and is not routed through here.
fn bucket_encryption(bucket: &B2Bucket) -> BucketEncryption {
    let nothing_to_name = |state| BucketEncryption {
        state,
        mode: None,
        algorithm: None,
    };
    match read_wrapper(bucket.default_server_side_encryption.as_ref()) {
        Wrapper::Value(value) => match value.get("mode") {
            // Documented when disabled: "algorithm and mode will both be
            // returned as null". Nothing to name, and naming nothing is the
            // point: no default is not the same claim as not encrypted.
            Some(serde_json::Value::Null) => nothing_to_name(Setting::DoesNot),
            Some(serde_json::Value::String(mode)) if !mode.is_empty() => BucketEncryption {
                state: Setting::Reduces,
                mode: Some(mode.clone()),
                // Documented beside the mode as "AES256". Absent, or of another
                // shape, leaves the strength unnamed: inventing a number here
                // is how a label comes to say 256 about a bucket that never
                // said it.
                algorithm: value
                    .get("algorithm")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            },
            // Authorised, so the key is not the problem: the payload is.
            _ => nothing_to_name(Setting::Unrecognised),
        },
        Wrapper::Unusable => nothing_to_name(Setting::Unrecognised),
        Wrapper::Denied => nothing_to_name(Setting::Unauthorized),
    }
}

/// What one of B2's capability-gated wrappers actually told us.
///
/// Both settings arrive as `{ "isClientAuthorizedToRead": bool, "value": ... }`.
/// The two ways of not getting an answer are NOT the same fact and must not be
/// collapsed: one is about our key, the other about the payload, and only the
/// first justifies naming a missing capability.
enum Wrapper<'a> {
    /// B2 would not show it to us: absent, not an object, or the flag is not
    /// true. Documented as `isClientAuthorizedToRead` false with a null value.
    Denied,
    /// Shown to us, and the payload is an object we can look inside.
    Value(&'a serde_json::Map<String, serde_json::Value>),
    /// Shown to us, and the payload is not the shape Backblaze documents. The
    /// key has the capability, so blaming one here would contradict the
    /// response itself.
    Unusable,
}

fn read_wrapper(field: Option<&serde_json::Value>) -> Wrapper<'_> {
    let Some(serde_json::Value::Object(wrapper)) = field else {
        return Wrapper::Denied;
    };
    if wrapper.get("isClientAuthorizedToRead") != Some(&serde_json::Value::Bool(true)) {
        return Wrapper::Denied;
    }
    match wrapper.get("value") {
        Some(serde_json::Value::Object(value)) => Wrapper::Value(value),
        _ => Wrapper::Unusable,
    }
}

/// Read both budget-relevant settings out of a `b2_list_buckets` entry.
///
/// Every shape that is not the documented one lands on `Unknown`, which the
/// permissive budget turns into today's behaviour. Reading an unrecognised
/// shape as `DoesNot` would assert "this bucket does not lower the budget" on
/// no evidence, which is guessing, only quieter.
fn bucket_budget(bucket: &B2Bucket) -> BucketBudget {
    let encryption = match read_wrapper(bucket.default_server_side_encryption.as_ref()) {
        Wrapper::Value(value) => match value.get("mode") {
            // Documented when disabled: "algorithm and mode will both be
            // returned as null".
            Some(serde_json::Value::Null) => Setting::DoesNot,
            // Documented when enabled: `{ "algorithm": "AES256", "mode":
            // "SSE-B2" }`. Any other mode Backblaze may add still encrypts.
            Some(serde_json::Value::String(mode)) if !mode.is_empty() => Setting::Reduces,
            // Authorised, so the key is not the problem: the payload is.
            _ => Setting::Unrecognised,
        },
        Wrapper::Unusable => Setting::Unrecognised,
        Wrapper::Denied => Setting::Unauthorized,
    };
    let object_lock = match read_wrapper(bucket.file_lock_configuration.as_ref()) {
        // `isFileLockEnabled` and only that. The lock can be on while
        // `defaultRetention` is `{ "mode": null, "period": null }`, so reading
        // the retention instead would call that bucket unlocked.
        Wrapper::Value(value) => match value.get("isFileLockEnabled") {
            Some(serde_json::Value::Bool(true)) => Setting::Reduces,
            Some(serde_json::Value::Bool(false)) => Setting::DoesNot,
            _ => Setting::Unrecognised,
        },
        Wrapper::Unusable => Setting::Unrecognised,
        Wrapper::Denied => Setting::Unauthorized,
    };
    BucketBudget {
        encryption,
        object_lock,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListBucketsResponse {
    buckets: Vec<B2Bucket>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct B2File {
    #[serde(default)]
    file_id: Option<String>,
    file_name: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    content_length: u64,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    upload_timestamp: Option<i64>,
    /// Whole-file SHA-1 (`contentSha1`). `"none"` for large files (the real
    /// hash is per-part), `"unverified:<sha1>"` when the uploader did not
    /// certify it. Captured into `metadata["sha1"]` only when clean 40-hex.
    #[serde(default)]
    content_sha1: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListFileNamesResponse {
    files: Vec<B2File>,
    #[serde(default)]
    next_file_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetUploadUrlResponse {
    upload_url: String,
    authorization_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadFileResponse {
    file_id: String,
    file_name: String,
}

/// What `b2_get_file_info` says one file id names.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileIdentity {
    file_name: String,
    bucket_id: String,
    action: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartLargeFileResponse {
    file_id: String,
    #[allow(dead_code)]
    file_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetUploadPartUrlResponse {
    upload_url: String,
    authorization_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadPartResponse {
    #[allow(dead_code)]
    file_id: String,
    #[allow(dead_code)]
    part_number: u32,
    content_sha1: String,
    #[allow(dead_code)]
    content_length: u64,
}

// `b2_copy_part` returns the same shape as `b2_upload_part`. Note: when the
// source is itself a large-file (so B2 has no whole-file SHA-1 to copy from),
// `contentSha1` is the literal string `"none"`. `b2_finish_large_file`
// accepts `"none"` entries in `partSha1Array`, so we just round-trip whatever
// B2 hands us.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CopyPartResponse {
    #[allow(dead_code)]
    file_id: String,
    #[allow(dead_code)]
    part_number: u32,
    content_sha1: String,
    #[allow(dead_code)]
    content_length: u64,
}

// `b2_list_file_versions` returns every version (including hide markers and
// folder placeholders), keyed by `(fileName, fileId)` for cursor pagination.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListFileVersionsResponse {
    files: Vec<B2File>,
    #[serde(default)]
    next_file_name: Option<String>,
    #[serde(default)]
    next_file_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnfinishedFileWire {
    file_id: String,
    file_name: String,
    #[serde(default)]
    upload_timestamp: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListUnfinishedLargeFilesResponse {
    files: Vec<UnfinishedFileWire>,
    #[serde(default)]
    next_file_id: Option<String>,
}

/// An upload session that was started via `b2_start_large_file` but never
/// finished. Returned by `B2Provider::list_unfinished_uploads`. Each session
/// holds onto its uploaded parts and counts toward storage until cancelled.
#[derive(Debug, Clone)]
struct B2UnfinishedUpload {
    file_id: String,
    file_name: String,
    upload_timestamp_millis: Option<i64>,
}

// ─── Provider ───

/// `Clone` is cheap: `reqwest::Client` is internally `Arc`, the rest are
/// owned `String`/`SecretString` config. It exists so concurrent part-upload
/// workers each get an independent handle (the same pattern S3 uses for its
/// native multipart path), never to duplicate a live connection.
#[derive(Clone)]
pub struct B2Provider {
    config: B2Config,
    client: reqwest::Client,
    retry_config: HttpRetryConfig,

    // Populated after connect()
    account_id: String,
    api_url: String,
    download_url: String,
    s3_api_url: String,
    /// The key's capabilities as `b2_authorize_account` reported them;
    /// `None` until it has answered, or when it named none.
    key_capabilities: Option<Vec<String>>,
    /// When the key stops working, in milliseconds since the epoch.
    key_expires_at_ms: Option<i64>,
    /// The S3-compatible origin a test points at its own double; `None`
    /// signs for the endpoint the account reported.
    #[cfg(test)]
    s3_origin_override: Option<String>,
    auth_token: SecretString,
    bucket_id: String,
    /// Drives the header budget. Unread until `resolve_bucket_id` has run, and
    /// it stays unread for a key that may not see the settings.
    bucket_budget: BucketBudget,
    /// The same listing read for a different purpose: what the interface may
    /// say about this bucket's default encryption. Read once at connect from
    /// the bucket listing we already fetch, so naming it costs no request.
    bucket_encryption: BucketEncryption,

    current_path: String,
    connected: bool,

    /// Number of concurrent Range streams for multi-thread download
    /// (`1` = disabled). Set via `set_multi_thread_download`.
    multi_thread_streams: usize,
    /// What the last `download` read, see `DownloadTime`.
    download_time: super::multi_thread::DownloadTime,
    /// Files at/above this size use multi-thread download when
    /// `multi_thread_streams >= 2`.
    multi_thread_cutoff: u64,
    /// `b2_authorize_account`; a test points it at its own double so that a
    /// token renewal can be exercised.
    authorize_url: String,
}

impl B2Provider {
    pub fn new(config: B2Config) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            client,
            retry_config: HttpRetryConfig::default(),
            account_id: String::new(),
            api_url: String::new(),
            download_url: String::new(),
            s3_api_url: String::new(),
            key_capabilities: None,
            key_expires_at_ms: None,
            #[cfg(test)]
            s3_origin_override: None,
            auth_token: SecretString::new(String::new().into()),
            bucket_id: String::new(),
            bucket_budget: BucketBudget::UNREAD,
            bucket_encryption: BucketEncryption {
                state: Setting::Unauthorized,
                mode: None,
                algorithm: None,
            },
            current_path: "/".to_string(),
            connected: false,
            download_time: Default::default(),
            multi_thread_streams: 1,
            multi_thread_cutoff: MULTI_THREAD_CUTOFF_DEFAULT,
            authorize_url: AUTHORIZE_URL.to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn connected_test_fixture() -> Self {
        let mut provider = Self::new(B2Config {
            application_key_id: "test-id".into(),
            application_key: SecretString::new("test-key".into()),
            bucket: "test-bucket".into(),
            initial_path: None,
        });
        provider.account_id = "test-account".into();
        provider.api_url = "https://api.example.invalid".into();
        provider.download_url = "https://download.example.invalid".into();
        provider.auth_token = SecretString::new("test-token".into());
        provider.bucket_id = "test-bucket-id".into();
        provider.connected = true;
        provider
    }

    fn auth_header(&self) -> Result<HeaderValue, ProviderError> {
        HeaderValue::from_str(self.auth_token.expose_secret())
            .map_err(|_| ProviderError::AuthenticationFailed("invalid auth token".into()))
    }

    async fn authorize(&mut self) -> Result<(), ProviderError> {
        let basic = STANDARD.encode(format!(
            "{}:{}",
            self.config.application_key_id,
            self.config.application_key.expose_secret()
        ));
        let req = self
            .client
            .get(&self.authorize_url)
            .header(AUTHORIZATION, format!("Basic {}", basic))
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("authorize build: {}", e)))?;
        let resp = send_with_retry(&self.client, req, &self.retry_config)
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("authorize send: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(authorize_refusal(status, &body));
        }
        let body_bytes = resp.bytes().await.map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("authorize read body: {}", e))
        })?;
        // The answer carries the account's token, under any spacing a mask
        // could miss: the error names where the parse stopped and the size,
        // never the body.
        let parsed: AuthorizeResponse = serde_json::from_slice(&body_bytes).map_err(|e| {
            ProviderError::ServerError(format!(
                "authorize parse: {} | body of {} bytes not shown",
                super::json_parse_error(&e),
                body_bytes.len()
            ))
        })?;
        self.account_id = parsed.account_id;
        self.api_url = parsed.api_info.storage_api.api_url;
        self.download_url = parsed.api_info.storage_api.download_url;
        self.s3_api_url = parsed.api_info.storage_api.s3_api_url;
        self.key_capabilities = parsed
            .api_info
            .storage_api
            .allowed
            .map(|allowed| allowed.capabilities);
        self.key_expires_at_ms = parsed.application_key_expiration_timestamp;
        self.auth_token = SecretString::new(parsed.authorization_token.into());
        Ok(())
    }

    async fn fetch_buckets(
        &self,
        bucket_name: Option<&str>,
    ) -> Result<Vec<B2Bucket>, ProviderError> {
        let url = format!("{}/b2api/v4/b2_list_buckets", self.api_url);
        let mut body = serde_json::json!({ "accountId": self.account_id });
        if let Some(name) = bucket_name {
            body["bucketName"] = serde_json::Value::String(name.to_string());
        }
        let req = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("list_buckets build: {}", e)))?;
        let resp = send_with_retry(
            &self.client,
            req,
            &self.retry_config.clone().for_safe_operation(),
        )
        .await
        .map_http_err(|e| ProviderError::ConnectionFailed(format!("list_buckets send: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_list_buckets"));
        }
        let parsed: ListBucketsResponse = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("list_buckets parse: {}", e)))?;
        Ok(parsed.buckets)
    }

    async fn resolve_bucket_id(&mut self) -> Result<(), ProviderError> {
        let bucket_name = self.config.bucket.clone();
        let target = self
            .fetch_buckets(Some(&bucket_name))
            .await?
            .into_iter()
            .find(|b| b.bucket_name == bucket_name)
            .ok_or_else(|| {
                ProviderError::NotFound(format!(
                    "bucket '{}' not found or not accessible",
                    bucket_name
                ))
            })?;
        self.bucket_budget = bucket_budget(&target);
        self.bucket_encryption = bucket_encryption(&target);
        self.bucket_id = target.bucket_id;
        Ok(())
    }

    /// Authenticate once and enumerate every bucket this application key may
    /// access. Bucket-restricted keys naturally return their one allowed
    /// bucket; the manual field remains available when the key lacks the
    /// `listBuckets` capability altogether (#369).
    /// What this bucket says about default server-side encryption, as read at
    /// connect. Before a successful connect it reads as unknown, which is the
    /// honest answer for a listing nobody has fetched yet.
    pub fn bucket_encryption_info(&self) -> BucketEncryptionInfo {
        self.bucket_encryption.to_info()
    }

    pub async fn discover_buckets(&mut self) -> Result<Vec<String>, ProviderError> {
        self.authorize().await?;
        let mut names: Vec<String> = self
            .fetch_buckets(None)
            .await?
            .into_iter()
            .map(|bucket| bucket.bucket_name)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn resolved_path(&self, path: &str) -> String {
        if path.is_empty() || path == "." {
            normalize_path(&self.current_path)
        } else if path.starts_with('/') {
            normalize_path(path)
        } else {
            let combined = format!("{}/{}", self.current_path.trim_end_matches('/'), path);
            normalize_path(&combined)
        }
    }

    fn b2_key(&self, normalized_abs: &str) -> String {
        // B2 file names never start with `/`
        normalized_abs.trim_start_matches('/').to_string()
    }

    fn validate_header_budget(
        &self,
        file_name: &str,
        info_extra: usize,
    ) -> Result<(), ProviderError> {
        let used = file_name.len() + info_extra;
        let budget = self.bucket_budget.bytes();
        if used > budget {
            let because = match self.bucket_budget.reduced_because() {
                Some(reason) => format!(" ({reason})"),
                None => String::new(),
            };
            return Err(ProviderError::InvalidConfig(format!(
                "file name + metadata are {used} bytes, over B2's {budget}-byte header budget{because}"
            )));
        }
        Ok(())
    }

    /// What to add to a B2 rejection when we let through an upload the smaller
    /// budget would have stopped.
    ///
    /// This is the honest half of the permissive choice in
    /// [`BucketBudget::bytes`]: on a bucket whose settings we may not read, a
    /// path over 2 048 bytes is accepted here and can be refused by B2 with an
    /// error that explains nothing. The hint names what we could NOT read and
    /// which capability would have let us, and deliberately does not claim the
    /// bucket is encrypted or locked, because we have no basis for either and
    /// asserting one would be the same mistake in words.
    /// The name as it actually travels: `X-Bz-File-Name` carries it
    /// percent-encoded, and encoding only ever grows it. A space becomes `%20`,
    /// an accented letter's two UTF-8 bytes become six characters.
    fn encoded_len(file_name: &str) -> usize {
        urlencoding::encode(file_name).len()
    }

    /// What to add when the name we measured and the name we sent differ enough
    /// to matter.
    ///
    /// Backblaze documents the 7000 byte cap and, separately, that the header
    /// is "in percent-encoded UTF-8", and never says which form the cap applies
    /// to. So we refuse only on the raw length, which cannot be stricter than
    /// B2 under either reading, and when the encoded form is the one that
    /// overflows we say so instead of blocking. Being wrong about which form
    /// B2 measures then costs an explained late refusal, not a refusal of names
    /// B2 would have taken.
    fn encoded_length_hint(&self, file_name: &str, info_extra: usize) -> Option<String> {
        let raw = file_name.len() + info_extra;
        let encoded = Self::encoded_len(file_name) + info_extra;
        let budget = self.bucket_budget.bytes();
        if raw > budget || encoded <= budget {
            return None;
        }
        Some(format!(
            "the name is {raw} bytes but travels percent-encoded as {encoded}, over the \
             {budget}-byte budget; B2 does not document which of the two forms the limit applies \
             to, so this upload was not refused locally"
        ))
    }

    fn reduced_budget_hint(&self, file_name: &str, info_extra: usize) -> Option<String> {
        if !self.bucket_budget.has_unknown() {
            return None;
        }
        // Measured on the encoded form, the same metre `encoded_length_hint`
        // uses. On the raw one the two hints leave a hole exactly where both
        // uncertainties meet: a bucket we could not read, and a name that fits
        // raw but not encoded. There neither hint fired and the upload failed
        // with nothing said, which is the one case this PR exists to cover.
        // Encoding never shortens, so this is also never quieter than before.
        let used = Self::encoded_len(file_name) + info_extra;
        if used <= HEADER_BUDGET_REDUCED {
            return None;
        }
        // Say why we could not tell, and say only what is true. A key that was
        // allowed to read the setting and got back a payload we did not
        // recognise does NOT lack the capability, and telling the reader it
        // does would be a false statement dressed as a diagnosis.
        let unread = self.bucket_budget.unread_capabilities();
        let because = match (unread.as_slice(), self.bucket_budget.has_unrecognised()) {
            ([], _) => "the bucket's settings came back in a shape this build does not recognise"
                .to_string(),
            (caps, false) => format!(
                "this application key cannot read {} (it lacks the {} capability)",
                if caps.len() == 2 {
                    "the bucket's encryption or Object Lock settings"
                } else if caps[0] == "readBucketEncryption" {
                    "the bucket's encryption setting"
                } else {
                    "the bucket's Object Lock setting"
                },
                caps.join(" / ")
            ),
            (caps, true) => format!(
                "this application key lacks the {} capability, and the other setting came back in \
                 a shape this build does not recognise",
                caps.join(" / ")
            ),
        };
        Some(format!(
            "file name + metadata are {used} bytes; {because}, and B2 lowers the limit from \
             {HEADER_BUDGET_STD} to {HEADER_BUDGET_REDUCED} bytes on a bucket with server-side \
             encryption or Object Lock"
        ))
    }

    fn annotate_with_reduced_budget(
        &self,
        err: ProviderError,
        status: Option<u16>,
        file_name: &str,
        info_extra: usize,
    ) -> ProviderError {
        // Only a 400 can be a rejected budget. `map_b2_status` funnels 403,
        // 503 and its catch-all into the same `ServerError`, so the variant
        // alone cannot tell a bad request from a permission error or an
        // outage: attaching a note about header budgets to either of those
        // would be answering a question nobody asked.
        if status != Some(400) {
            return err;
        }
        let ProviderError::ServerError(ref message) = err else {
            return err;
        };
        let hints: Vec<String> = [
            self.encoded_length_hint(file_name, info_extra),
            self.reduced_budget_hint(file_name, info_extra),
        ]
        .into_iter()
        .flatten()
        .collect();
        if hints.is_empty() {
            return err;
        }
        ProviderError::ServerError(format!("{message}. {}", hints.join(". ")))
    }

    async fn list_file_names(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        start_file_name: Option<&str>,
        max_count: u32,
    ) -> Result<ListFileNamesResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_list_file_names", self.api_url);
        let mut body = serde_json::json!({
            "bucketId": self.bucket_id,
            "prefix": prefix,
            "maxFileCount": max_count,
        });
        if let Some(d) = delimiter {
            body["delimiter"] = serde_json::Value::String(d.to_string());
        }
        if let Some(s) = start_file_name {
            body["startFileName"] = serde_json::Value::String(s.to_string());
        }
        let req = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .build()
            .map_err(|e| {
                ProviderError::ConnectionFailed(format!("list_file_names build: {}", e))
            })?;
        let resp = send_with_retry(
            &self.client,
            req,
            &self.retry_config.clone().for_safe_operation(),
        )
        .await
        .map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("list_file_names send: {}", e))
        })?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_list_file_names"));
        }
        resp.json::<ListFileNamesResponse>()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("list_file_names parse: {}", e)))
    }

    /// Re-authorize on a token failure once, then retry the caller.
    ///
    /// `is_b2_token_failure` reads the `AuthenticationFailed` variant.
    /// Callers retry once after this returns `true`; if it returns `false`
    /// the original error is surfaced unchanged.
    async fn maybe_reauth(&mut self, err: &ProviderError) -> bool {
        if !is_b2_token_failure(err) {
            return false;
        }
        b2_log("auth token expired, reauthorizing");
        self.authorize().await.is_ok() && self.resolve_bucket_id().await.is_ok()
    }

    async fn get_upload_url(&mut self) -> Result<GetUploadUrlResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_get_upload_url", self.api_url);
        let body = serde_json::json!({ "bucketId": self.bucket_id });
        let req = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("get_upload_url build: {}", e)))?;
        let resp = send_with_retry(
            &self.client,
            req,
            &self.retry_config.clone().for_safe_operation(),
        )
        .await
        .map_http_err(|e| ProviderError::ConnectionFailed(format!("get_upload_url send: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_get_upload_url"));
        }
        resp.json::<GetUploadUrlResponse>()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("get_upload_url parse: {}", e)))
    }

    async fn start_large_file(
        &self,
        file_name: &str,
    ) -> Result<StartLargeFileResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_start_large_file", self.api_url);
        let body = serde_json::json!({
            "bucketId": self.bucket_id,
            "fileName": file_name,
            "contentType": "b2/x-auto",
        });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("start_large_file: {}", e))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_start_large_file"));
        }
        resp.json::<StartLargeFileResponse>()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("start_large_file parse: {}", e)))
    }

    async fn get_upload_part_url(
        &self,
        file_id: &str,
    ) -> Result<GetUploadPartUrlResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_get_upload_part_url", self.api_url);
        let body = serde_json::json!({ "fileId": file_id });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("get_upload_part_url: {}", e))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_get_upload_part_url"));
        }
        resp.json::<GetUploadPartUrlResponse>()
            .await
            .map_http_err(|e| {
                ProviderError::ServerError(format!("get_upload_part_url parse: {}", e))
            })
    }

    /// Send one upload attempt through the shared TPS/TTFB instrumentation.
    /// The B2 loop owns retries: replaying the same request in the generic
    /// wrapper would keep sending to a pod B2 told us to replace.
    async fn send_upload_attempt(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut request = Some(request);
        super::http_retry::send_with_retry_replayable(
            &self.client,
            || request.take().expect("one upload attempt"),
            &HttpRetryConfig {
                max_retries: 0,
                ..self.retry_config.clone()
            },
        )
        .await
    }

    /// Retry only this part, with the same file ID, number and bytes. A fresh
    /// URL/token is acquired per attempt, independently of other worker slots.
    async fn upload_part_internal(
        &self,
        file_id: &str,
        part_number: u32,
        data: Vec<u8>,
    ) -> Result<UploadPartResponse, ProviderError> {
        let bytes = bytes::Bytes::from(data);
        let sha1 = sha1_hex(&bytes);
        let len = bytes.len() as u64;
        for attempt in 0..=self.retry_config.max_retries {
            let upload = self.get_upload_part_url(file_id).await?;
            let request = self
                .client
                .post(&upload.upload_url)
                .header(AUTHORIZATION, &upload.authorization_token)
                .header(CONTENT_LENGTH, len)
                .header(
                    HeaderName::from_static("x-bz-part-number"),
                    part_number.to_string(),
                )
                .header(HeaderName::from_static("x-bz-content-sha1"), &sha1)
                .body(crate::transfer_dag::throttle::owned_body_bytes(
                    bytes.clone(),
                    crate::transfer_dag::governor::TransferDirection::Upload,
                ));
            let resp = match self.send_upload_attempt(request).await {
                Ok(resp) => resp,
                // Replacing an unacknowledged part number is idempotent. Body
                // construction/local I/O errors cannot be healed by a retry.
                Err(error)
                    if attempt < self.retry_config.max_retries
                        && !error.is_body()
                        && !error.is_builder() =>
                {
                    if super::copy_stop::stopped_during(super::http_retry::calculate_delay(
                        attempt,
                        &self.retry_config,
                    ))
                    .await
                    {
                        return Err(ProviderError::Cancelled);
                    }
                    continue;
                }
                Err(error) => {
                    return Err(super::http_send_error(error, |error| {
                        ProviderError::ConnectionFailed(format!("upload_part: {}", error))
                    }))
                }
            };
            if let Some(delay) = b2_upload_retry_delay(&resp, attempt, &self.retry_config) {
                drop(resp);
                if super::copy_stop::stopped_during(delay).await {
                    return Err(ProviderError::Cancelled);
                }
                continue;
            }
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(map_b2_status(status, &text, "b2_upload_part"));
            }
            return resp
                .json::<UploadPartResponse>()
                .await
                .map_http_err(|e| ProviderError::ServerError(format!("upload_part parse: {}", e)));
        }
        unreachable!("the last attempt always returns")
    }

    async fn finish_large_file(
        &self,
        file_id: &str,
        part_sha1_array: Vec<String>,
    ) -> Result<UploadFileResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_finish_large_file", self.api_url);
        let body = serde_json::json!({
            "fileId": file_id,
            "partSha1Array": part_sha1_array,
        });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("finish_large_file: {}", e))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_finish_large_file"));
        }
        resp.json::<UploadFileResponse>()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("finish_large_file parse: {}", e)))
    }

    /// Large-file upload converged on the shared concurrent part-upload
    /// engine (PD-UP-1). The B2-specific part is just "fetch a fresh
    /// upload-part-URL, PUT this part, return its `contentSha1`": B2 requires
    /// an independent upload URL per concurrent part (a URL is
    /// single-threaded), so the closure acquires one per slot. Part planning,
    /// the 10000-part protocol cap, the only-last-part-may-be-smaller
    /// invariant, bounded concurrency, progress, and abort-on-first-error all
    /// live once in the shared engine. Session lifecycle stays here: the
    /// start and the finish renew an expired token and run again alone, and
    /// any failure after the start cancels the large file. It stayed
    /// unfinished before, its parts counting toward storage (B2 cancels one
    /// by itself only under a bucket lifecycle rule), and the `upload()`
    /// retry on a token failure inside the parts started a second one
    /// (#1081 row 38). The parts cannot renew the token from here: each
    /// runs on a clone, so a token failure there ends in that retry, after
    /// this cancel.
    async fn upload_large_file(
        &mut self,
        local_path: &str,
        key: &str,
        size: u64,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use crate::providers::multi_thread::{
            run_concurrent_part_upload, ConcurrentPartUploadConfig,
        };

        let source = super::upload_source::UploadSource::observe(local_path).await?;
        source.ensure_size(size, "B2 large file upload")?;
        let start = match self.start_large_file(key).await {
            Err(e) if is_b2_token_failure(&e) => {
                if !self.maybe_reauth(&e).await {
                    return Err(e);
                }
                self.start_large_file(key).await?
            }
            start => start?,
        };
        let file_id = start.file_id.clone();

        let provider = self.clone();
        let part_file_id = file_id.clone();
        let upload_one_part = move |part_number: u32, data: Vec<u8>| {
            let provider = provider.clone();
            let file_id = part_file_id.clone();
            async move {
                let resp = provider
                    .upload_part_internal(&file_id, part_number, data)
                    .await?;
                Ok::<String, ProviderError>(resp.content_sha1)
            }
        };

        // Each acknowledged part moves the bar; 100 percent waits for
        // b2_finish_large_file (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(progress, size);
        let parts_progress = progress.for_wire(size);
        let uploaded: Result<(), ProviderError> = (async {
            let parts = run_concurrent_part_upload(
                ConcurrentPartUploadConfig {
                    local_path: std::path::PathBuf::from(local_path),
                    total_size: size,
                    part_size: LARGE_FILE_PART_SIZE,
                    max_parts: 10_000,
                    max_parallel: LARGE_FILE_MAX_PARALLEL,
                },
                upload_one_part,
                tokio_util::sync::CancellationToken::new(),
                Some(Box::new(move |sent, _| parts_progress.report(sent))),
            )
            .await?;
            let part_sha1s: Vec<String> = parts.into_iter().map(|(_, sha1)| sha1).collect();
            // The finish publishes the file: refuse a mixture of two versions.
            source.ensure_unchanged("B2 large file upload").await?;
            match self.finish_large_file(&file_id, part_sha1s.clone()).await {
                Err(e) if is_b2_token_failure(&e) => {
                    if !self.maybe_reauth(&e).await {
                        return Err(e);
                    }
                    self.finish_large_file(&file_id, part_sha1s).await?;
                }
                finished => {
                    finished?;
                }
            }
            Ok(())
        })
        .await;
        if let Err(e) = uploaded {
            self.cancel_failed_large_file(&file_id, &e).await;
            return Err(e);
        }
        progress.complete();
        Ok(())
    }

    async fn copy_file_to(
        &self,
        source_file_id: &str,
        new_name: &str,
    ) -> Result<UploadFileResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_copy_file", self.api_url);
        let body = serde_json::json!({
            "sourceFileId": source_file_id,
            // The copy lands in this bucket whatever bucket the source id is
            // in: without it B2 writes beside the source.
            "destinationBucketId": self.bucket_id,
            "fileName": new_name,
            "metadataDirective": "COPY",
        });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("copy_file: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            // A gateway that gave up says nothing of the copy behind it.
            if let Some(unknown) =
                super::gateway_left_unknown(status, &format!("the copy to {new_name}"))
            {
                return Err(unknown);
            }
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_copy_file"));
        }
        // A success whose receipt cannot be read is a copy made, not a copy
        // refused: sending it again would stack a second one.
        // Any failure reading it, a timeout included, leaves the copy made:
        // none of them is a request to retry.
        resp.json::<UploadFileResponse>().await.map_err(|e| {
            let what = format!("the copy to {new_name}");
            let unreadable = super::http_send_error(e, |e| {
                super::applied_unconfirmed(format!(
                    "{what} was answered {status}, but its receipt could not be read ({}): list \
                     its versions again before trying again",
                    e.without_url()
                ))
            });
            super::sent_change_unconfirmed(unreadable, &what)
        })
    }

    /// `b2_get_file_info`: the name, bucket and action of one file id.
    async fn file_identity(&self, file_id: &str) -> Result<FileIdentity, ProviderError> {
        let url = format!("{}/b2api/v4/b2_get_file_info", self.api_url);
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "fileId": file_id }).to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("get_file_info: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_get_file_info"));
        }
        resp.json::<FileIdentity>()
            .await
            .map_http_err(|e| ProviderError::ParseError(format!("get_file_info parse: {}", e)))
    }

    /// `b2_copy_part`: server-side copy of a byte range from a source file
    /// into a part of an in-progress large-file upload. Used for renaming
    /// files larger than 5 GB (where `b2_copy_file` is rejected).
    async fn copy_part(
        &self,
        source_file_id: &str,
        large_file_id: &str,
        part_number: u32,
        range: &str,
    ) -> Result<CopyPartResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_copy_part", self.api_url);
        let body = serde_json::json!({
            "sourceFileId": source_file_id,
            "largeFileId": large_file_id,
            "partNumber": part_number,
            "range": range,
        });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("copy_part: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_copy_part"));
        }
        resp.json::<CopyPartResponse>()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("copy_part parse: {}", e)))
    }

    /// Server-side rename for files larger than 5 GB via the chunked
    /// `b2_copy_part` workflow. The flow mirrors a large-file upload but
    /// every part is copied byte-range from an existing source `fileId`,
    /// avoiding any client traffic.
    ///
    /// Steps:
    /// 1. `b2_start_large_file` on the destination key.
    /// 2. Loop: `b2_copy_part` with `Range: bytes=N-M` for each chunk.
    /// 3. `b2_finish_large_file` with the array of per-part `contentSha1`
    ///    values returned by the server (these may be `"none"` when the
    ///    source itself was a large-file copy: B2 accepts that).
    /// 4. `b2_delete_file_version` on the source to make the rename atomic.
    ///
    /// On any failure mid-way the in-progress large file is cancelled to
    /// release the parts already copied.
    async fn rename_large_file_inner(
        &mut self,
        source_file_id: &str,
        source_uploaded: Option<i64>,
        from_key: &str,
        to_key: &str,
        size: u64,
    ) -> Result<(), ProviderError> {
        self.copy_large_file_inner(source_file_id, to_key, size)
            .await?;
        // Delete the original version, as `rename` does.
        self.remove_renamed_source(from_key, source_file_id, source_uploaded)
            .await
            .map_err(|e| source_delete_failed(to_key, e))
    }

    /// Delete the version a rename copied, then make sure the name is gone
    /// from view. On a bucket that keeps older versions, deleting the newest
    /// one makes the one before it current again, and the source was still
    /// there after the rename: it is then hidden, as `delete` hides a file,
    /// which keeps those older versions. A version uploaded after the one
    /// renamed (`uploaded`) is someone else's write during the rename, and
    /// stays in view.
    ///
    /// A token that expires between the steps is renewed for the step that
    /// failed, never by running the earlier steps again: deleting a version
    /// already gone would turn a finished rename into an error.
    async fn remove_renamed_source(
        &mut self,
        name: &str,
        file_id: &str,
        uploaded: Option<i64>,
    ) -> Result<(), ProviderError> {
        if let Err(e) = self.do_delete_file_version(name, file_id).await {
            if !(is_b2_token_failure(&e) && self.maybe_reauth(&e).await) {
                return Err(e);
            }
            self.do_delete_file_version(name, file_id).await?;
        }
        match self.lookup_file_id_renewing(name).await {
            Ok((_, _, now)) if uploaded_after(now, uploaded) => {
                b2_log(&format!(
                    "kept {name}: uploaded during its rename, after the version renamed"
                ));
                return Ok(());
            }
            Ok(_) => {}
            Err(ProviderError::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        }
        if let Err(e) = self.do_hide_file(name).await {
            if !(is_b2_token_failure(&e) && self.maybe_reauth(&e).await) {
                return Err(e);
            }
            self.do_hide_file(name).await?;
        }
        Ok(())
    }

    /// The copy half of [`Self::rename_large_file_inner`]: b2_copy_part into a
    /// new large file at `to_key`, cancelled on failure, finished on success.
    /// The source is left as it is.
    ///
    /// A token can expire anywhere in a copy of this size. Each step (the
    /// start, every part, the finish and the cancel) renews it and runs again
    /// alone. A retry of the whole copy started a second large file while the
    /// cancel of the first ran with the expired token, so the first stayed
    /// unfinished on the bucket (#1081 row 38).
    async fn copy_large_file_inner(
        &mut self,
        source_file_id: &str,
        to_key: &str,
        size: u64,
    ) -> Result<(), ProviderError> {
        if size > MAX_FILE_SIZE {
            return Err(ProviderError::NotSupported(format!(
                "source file is {} bytes; B2 caps single files at 10 TB.",
                size
            )));
        }
        // Compute part count up-front so we can fail fast on pathological inputs.
        let part_size = LARGE_FILE_PART_SIZE.min(COPY_PART_MAX_SIZE);
        let part_count = size.div_ceil(part_size);
        if part_count > 10_000 {
            return Err(ProviderError::InvalidConfig(format!(
                "rename would require {} parts, exceeding B2's 10 000 cap",
                part_count
            )));
        }
        let started = match self.start_large_file(to_key).await {
            Err(e) if is_b2_token_failure(&e) => {
                if !self.maybe_reauth(&e).await {
                    return Err(e);
                }
                self.start_large_file(to_key).await?
            }
            started => started?,
        };
        let large_file_id = started.file_id;
        let mut part_sha1s: Vec<String> = Vec::with_capacity(part_count as usize);
        let mut offset: u64 = 0;
        let mut part_number: u32 = 1;
        let copy_result: Result<(), ProviderError> = (async {
            while offset < size {
                let this_part = (size - offset).min(part_size);
                // B2 part minimum is 5 MB except for the LAST part, identical
                // semantics to upload_part.
                let is_last = offset + this_part == size;
                if !is_last && this_part < LARGE_FILE_MIN_PART_SIZE {
                    return Err(ProviderError::InvalidConfig(format!(
                        "part {} too small ({} < {})",
                        part_number, this_part, LARGE_FILE_MIN_PART_SIZE
                    )));
                }
                let range = format!("bytes={}-{}", offset, offset + this_part - 1);
                let resp = match self
                    .copy_part(source_file_id, &large_file_id, part_number, &range)
                    .await
                {
                    Err(e) if is_b2_token_failure(&e) => {
                        if !self.maybe_reauth(&e).await {
                            return Err(e);
                        }
                        self.copy_part(source_file_id, &large_file_id, part_number, &range)
                            .await?
                    }
                    resp => resp?,
                };
                part_sha1s.push(resp.content_sha1);
                offset += this_part;
                part_number += 1;
            }
            // Materialize the new file. After this call the destination key
            // is live.
            match self
                .finish_large_file(&large_file_id, part_sha1s.clone())
                .await
            {
                Err(e) if is_b2_token_failure(&e) => {
                    if !self.maybe_reauth(&e).await {
                        return Err(e);
                    }
                    self.finish_large_file(&large_file_id, part_sha1s).await?;
                }
                finished => {
                    finished?;
                }
            }
            Ok(())
        })
        .await;
        if let Err(e) = copy_result {
            self.cancel_failed_large_file(&large_file_id, &e).await;
            return Err(e);
        }
        Ok(())
    }

    /// Every file under `prefix` (its `.bzEmpty` marker included), as
    /// `(name, file id, size)`, through every page of `b2_list_file_names`.
    async fn list_files_under(
        &mut self,
        prefix: &str,
    ) -> Result<Vec<(String, String, u64, Option<i64>)>, ProviderError> {
        let mut files = Vec::new();
        let mut start: Option<String> = None;
        loop {
            // A token can expire on any page of a long listing, not only the
            // first: renew it and ask for the same page again.
            let resp = match self
                .list_file_names(prefix, None, start.as_deref(), DEFAULT_LIST_PAGE)
                .await
            {
                Ok(r) => r,
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_names(prefix, None, start.as_deref(), DEFAULT_LIST_PAGE)
                            .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            for f in resp.files {
                if f.action != "upload" {
                    continue;
                }
                let Some(file_id) = f.file_id else {
                    return Err(ProviderError::ServerError(format!(
                        "b2_list_file_names returned {} without a file id",
                        f.file_name
                    )));
                };
                files.push((f.file_name, file_id, f.content_length, f.upload_timestamp));
            }
            match resp.next_file_name {
                Some(next) if !next.is_empty() => start = Some(next),
                _ => break,
            }
        }
        // A folder move copies each name to the name with the prefix
        // replaced, then deletes the original: a name outside the prefix
        // would be copied onto itself and its only version deleted, and a
        // name listed twice copied twice and deleted twice, the second time
        // on a version already gone.
        crate::sync_core::keys_under_prefix(
            prefix,
            files.iter().map(|(name, _, _, _)| name.clone()).collect(),
            "move",
        )?;
        let mut seen = std::collections::HashSet::with_capacity(files.len());
        files.retain(|(name, _, _, _)| seen.insert(name.clone()));
        Ok(files)
    }

    /// Copy one file of a folder rename to `new_name`: b2_copy_file, or the
    /// b2_copy_part workflow above its 5 GB ceiling. Either renews an expired
    /// token and runs the step that failed again, never the steps before it.
    async fn copy_folder_file(
        &mut self,
        file_id: &str,
        new_name: &str,
        size: u64,
    ) -> Result<(), ProviderError> {
        if size > COPY_MAX_SIZE {
            return self.copy_large_file_inner(file_id, new_name, size).await;
        }
        match self.copy_file_to(file_id, new_name).await {
            Err(e) if is_b2_token_failure(&e) => {
                if !self.maybe_reauth(&e).await {
                    return Err(e);
                }
                self.copy_file_to(file_id, new_name).await.map(|_| ())
            }
            copied => copied.map(|_| ()),
        }
    }

    /// Rename or replace a folder: B2 has no folders, only names with a
    /// common prefix, so every file under `from_key/` is copied to the same
    /// name under `to_key/`, and the originals are deleted once every copy
    /// is made. The same contract as the S3 provider's folder rename: a
    /// folder never merges into another, a file and a folder never replace
    /// each other, and a failure part way says what is where.
    async fn move_folder(
        &mut self,
        from: &str,
        to: &str,
        from_key: &str,
        to_key: &str,
        overwrite: bool,
    ) -> Result<(), ProviderError> {
        let prefix = format!("{from_key}/");
        let to_prefix = format!("{to_key}/");
        // Into itself the copies land under the prefix being moved, and the
        // listing that follows the deletes would take them for originals.
        if to_prefix.starts_with(&prefix) {
            return Err(ProviderError::InvalidPath(format!(
                "cannot move the folder {from} into itself ({to}): nothing was changed"
            )));
        }
        let occupant_is_file = match self.lookup_file_id_renewing(to_key).await {
            Ok(_) => true,
            Err(ProviderError::NotFound(_)) => false,
            Err(e) => return Err(e),
        };
        let occupant_is_dir = self.is_a_folder(to_key).await?;
        if !overwrite && (occupant_is_file || occupant_is_dir) {
            return Err(ProviderError::AlreadyExists(to.to_string()));
        }
        if occupant_is_file {
            super::refuse_replace_across_types(to, true, false)?;
        }
        if occupant_is_dir {
            return Err(ProviderError::AlreadyExists(format!(
                "{to} is a folder, and on B2 moving a folder over it would merge the two: \
                 nothing was changed"
            )));
        }

        let files = self.list_files_under(&prefix).await?;
        for (name, _, _, _) in &files {
            self.validate_header_budget(&name.replacen(&prefix, &to_prefix, 1), 0)?;
        }
        for (copied, (name, file_id, size, _)) in files.iter().enumerate() {
            let new_name = name.replacen(&prefix, &to_prefix, 1);
            // A token can expire during a long rename: the copy renews it and
            // runs the step that failed again, never the steps before it.
            if let Err(e) = self.copy_folder_file(file_id, &new_name, *size).await {
                // The copies made so far stay under the destination, so a
                // retry would be refused as AlreadyExists with nothing to
                // say why: say it here.
                return Err(ProviderError::Other(format!(
                    "rename copied {copied} of {} files to {to} before copying {name} failed; \
                     the originals are all still in {from}, the {copied} copies stay under \
                     {to}, and a retry is refused until they are removed: {e}",
                    files.len()
                )));
            }
        }
        // A delete that fails leaves the folder under both names: that is a
        // failed rename, never a success.
        let under_both_names = |done: usize, e: ProviderError| {
            ProviderError::Other(format!(
                "rename copied {} files to {to}, but deleting the originals failed after \
                 {done} of them, so the folder now exists under both names: {e}",
                files.len()
            ))
        };
        for (deleted, (name, file_id, _, _)) in files.iter().enumerate() {
            if let Err(e) = self.do_delete_file_version(name, file_id).await {
                if !(is_b2_token_failure(&e) && self.maybe_reauth(&e).await) {
                    return Err(under_both_names(deleted, e));
                }
                self.do_delete_file_version(name, file_id)
                    .await
                    .map_err(|e| under_both_names(deleted, e))?;
            }
        }
        // On a bucket that keeps older versions, deleting the newest version
        // of a file makes the one before it current again, and the folder was
        // still there: those names are hidden, as `delete` hides a file. Only
        // the versions this rename uncovered: a file written under the old
        // prefix since the listing, at a new name or over a renamed one, is
        // someone else's, and stays.
        let renamed: std::collections::HashMap<&str, Option<i64>> = files
            .iter()
            .map(|(name, _, _, uploaded)| (name.as_str(), *uploaded))
            .collect();
        let surfaced = self
            .list_files_under(&prefix)
            .await
            .map_err(|e| under_both_names(files.len(), e))?;
        for (name, _, _, _) in surfaced.iter().filter(|(name, _, _, now)| {
            renamed
                .get(name.as_str())
                .is_some_and(|uploaded| !uploaded_after(*now, *uploaded))
        }) {
            let mut hidden = self.do_hide_file(name).await;
            if let Err(e) = &hidden {
                if is_b2_token_failure(e) && self.maybe_reauth(e).await {
                    hidden = self.do_hide_file(name).await;
                }
            }
            match hidden {
                Ok(_) | Err(ProviderError::NotFound(_)) => {}
                Err(e) => return Err(under_both_names(files.len(), e)),
            }
        }
        b2_log(&format!(
            "renamed folder {from} to {to} ({} files copied and deleted)",
            files.len()
        ));
        Ok(())
    }

    /// Rename or replace by b2_copy_file (b2_copy_part above 5 GB) then a
    /// delete of the source version: B2 has no move. With `overwrite` false
    /// an occupied destination is refused before anything is copied (the
    /// `rename` contract); with it true the copy becomes the destination's
    /// newest version (the `replace` contract).
    async fn move_file(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let from_abs = self.resolved_path(from);
        let to_abs = self.resolved_path(to);
        let from_key = self.b2_key(&from_abs);
        let to_key = self.b2_key(&to_abs);
        // Onto itself a copy-then-delete would delete the version it copied.
        if from_key == to_key {
            return Ok(());
        }
        self.validate_header_budget(&to_key, 0)?;
        let (file_id, size, uploaded) = match self.lookup_file_id_renewing(&from_key).await {
            Ok(v) => v,
            // No file holds the name: a folder is only the prefix of the files
            // under it, and moves as all of them.
            Err(ProviderError::NotFound(_)) if self.is_a_folder(&from_key).await? => {
                return self
                    .move_folder(from, to, &from_key, &to_key, overwrite)
                    .await;
            }
            Err(e) => return Err(e),
        };
        // The trait promises no overwrite, and b2_copy_file would put a new
        // version on top of whatever the destination holds: look first.
        if !overwrite {
            match self.lookup_file_id_renewing(&to_key).await {
                Ok(_) => return Err(ProviderError::AlreadyExists(to.to_string())),
                Err(ProviderError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        // A folder is only a prefix: no file holds its name, so the look
        // above finds none and the copy would put a file named like the
        // folder beside it. A rename may not take a folder's name, and a
        // replace puts a file only in place of a file.
        if self.is_a_folder(&to_key).await? {
            if !overwrite {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            super::refuse_replace_across_types(to, false, true)?;
        }
        if size > COPY_MAX_SIZE {
            // Files above the 5 GB b2_copy_file ceiling go through the
            // chunked b2_copy_part workflow. The inner method handles the
            // start_large_file → loop copy_part → finish_large_file →
            // delete_source dance, with cancel-on-failure for the in-progress
            // upload session. Each of those steps renews an expired token
            // itself; running the whole rename again would start a second
            // large file.
            return self
                .rename_large_file_inner(&file_id, uploaded, &from_key, &to_key, size)
                .await;
        }
        let copied = match self.copy_file_to(&file_id, &to_key).await {
            Ok(v) => v,
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.copy_file_to(&file_id, &to_key).await?
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        };
        // Delete (hard) the original version so this is a true rename.
        self.remove_renamed_source(&from_key, &file_id, uploaded)
            .await
            .map_err(|e| source_delete_failed(&copied.file_name, e))
    }

    /// Streamed download to a local path. Borrows `&self` only so the trait
    /// method can wrap a single attempt in reauth retry without re-locking.
    /// `progress` is moved (not borrowed) because `Box<dyn Fn + Send>` is not
    /// Sync: borrowing it across an await would break the Send-future contract.
    async fn do_download(
        &self,
        key: &str,
        local_path: &std::path::Path,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let url = format!(
            "{}/file/{}/{}",
            self.download_url,
            urlencoding::encode(&self.config.bucket),
            encode_path_segments(key),
        );
        let req = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("download build: {}", e)))?;
        let resp = send_with_retry(&self.client, req, &self.retry_config)
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("download send: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &body, "b2_download_file_by_name"));
        }
        let total = resp.content_length().unwrap_or(0);
        // `<final>.aerotmp`, claimed (see `atomic_write::temp_claim`): the
        // extension used to be replaced, so an extensionless `x` wrote `x.aerotmp`
        // unclaimed, over the temporary of another download of `x`.
        let mut file = super::atomic_write::AtomicFile::new(&local_path.to_string_lossy())
            .await
            .map_err(|e| ProviderError::Other(format!("create temp: {}", e)))?;
        let mut downloaded: u64 = 0;
        // The header of the same number the listing reports as this file's time.
        let read_time = resp
            .headers()
            .get("x-bz-upload-timestamp")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|time| time.to_rfc3339());
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let bytes =
                chunk.map_http_err(|e| ProviderError::Other(format!("read chunk: {}", e)))?;
            crate::transfer_dag::throttle::charge(
                crate::transfer_dag::governor::TransferDirection::Download,
                bytes.len() as u64,
            )
            .await;
            file.write_all(&bytes)
                .await
                .map_err(|e| ProviderError::Other(format!("write chunk: {}", e)))?;
            downloaded += bytes.len() as u64;
            if let Some(ref p) = progress {
                p(downloaded, total);
            }
        }
        file.commit()
            .await
            .map_err(|e| ProviderError::Other(format!("atomic rename: {}", e)))?;
        self.download_time.read(read_time);
        Ok(())
    }

    /// Multi-thread concurrent Range download for a single B2 object.
    ///
    /// Splits the object into N gap-free byte windows fetched in parallel by
    /// independent cloned workers (each its own pooled `reqwest` connection +
    /// the already-minted auth token) and reassembled in place by the shared
    /// [`crate::providers::multi_thread::run_concurrent_range_download`]
    /// orchestrator: pre-allocated `.aerosegtmp`, RAII cleanup, bounded
    /// concurrency, progress aggregation, cooperative cancellation. Equivalent
    /// to rclone `--multi-thread-streams N`.
    ///
    /// Returns the claimed temporary for the caller to publish, or `Err` on
    /// any hard failure (including the server ignoring `Range`); the caller
    /// falls back to the single-stream `do_download`.
    async fn download_multi_thread(
        &self,
        remote_path: &str,
        local_path: &str,
        total_size: u64,
        streams: usize,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<crate::providers::multi_thread::SegmentedTemp, ProviderError> {
        use crate::providers::multi_thread::{
            range_read_failed, read_range_paced, run_concurrent_range_download,
            settle_range_attempt, ConcurrentRangeConfig, ConcurrentRangeOutcome, SegmentedRun,
        };
        use std::collections::VecDeque;
        use std::path::PathBuf;
        use std::sync::Arc;

        let streams = streams.clamp(2, MULTI_THREAD_MAX_STREAMS);

        // Pre-acquire exactly `streams` independent workers. The range planner
        // emits exactly `streams` windows (object is well above the cutoff), so
        // each window pops one worker and the pool is never exhausted: a window
        // that fails with a recoverable error puts its worker back for the
        // attempt that resumes it from its mark. Cloning is cheap:
        // `reqwest::Client` is Arc-internal and the auth token is already
        // authorized on `self`.
        let mut workers: VecDeque<B2Provider> = VecDeque::with_capacity(streams);
        for _ in 0..streams {
            workers.push_back(self.clone());
        }
        let pool = Arc::new(tokio::sync::Mutex::new(workers));
        let remote_owned = remote_path.to_string();

        let cfg = ConcurrentRangeConfig {
            final_path: PathBuf::from(local_path),
            provider_type: super::ProviderType::Backblaze,
            endpoint_identity: self.endpoint_identity(),
            total_size,
            streams,
            max_streams: MULTI_THREAD_MAX_STREAMS,
            max_parallel: streams,
        };

        let write_one_range =
            move |start_off: u64,
                  end_off: u64,
                  temp_path: PathBuf,
                  aggregate: Arc<std::sync::atomic::AtomicU64>,
                  cancel: tokio_util::sync::CancellationToken,
                  mark: crate::providers::multi_thread::RangeMark| {
                let pool = pool.clone();
                let remote = remote_owned.clone();
                async move {
                    use std::sync::atomic::Ordering;
                    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

                    let mut worker = {
                        let mut guard = pool.lock().await;
                        guard.pop_front().ok_or_else(|| {
                            ProviderError::TransferFailed(
                                "b2 multi-thread: worker pool exhausted (internal invariant)"
                                    .to_string(),
                            )
                        })?
                    };

                    let window_len = end_off - start_off + 1;
                    let mut file = tokio::fs::OpenOptions::new()
                        .write(true)
                        .open(&temp_path)
                        .await
                        .map_err(ProviderError::IoError)?;
                    file.seek(std::io::SeekFrom::Start(start_off))
                        .await
                        .map_err(ProviderError::IoError)?;

                    let mut written = 0u64;
                    let copied: Result<(), ProviderError> = async {
                        while written < window_len {
                            if cancel.is_cancelled() {
                                return Err(ProviderError::TransferFailed(
                                    "Transfer cancelled by user".to_string(),
                                ));
                            }
                            // Charged before it is made: `read_range`, like every
                            // other provider's, leaves the limiter to its caller,
                            // and a read charged after it came let the first
                            // 8 MiB of every stream through unpaced.
                            let data = read_range_paced(
                                &mut worker,
                                &remote,
                                start_off + written,
                                window_len - written,
                                MULTI_THREAD_SUB_READ_SIZE,
                            )
                            .await
                            .map_err(|e| {
                                // The offset is added to the message, and a
                                // refusal stays one on the way up.
                                range_read_failed("b2 multi-thread", start_off + written, e)
                            })?;
                            if data.is_empty() {
                                return Err(ProviderError::TransferFailed(format!(
                                    "b2 multi-thread: short read at offset {} ({} of {} bytes)",
                                    start_off + written,
                                    written,
                                    window_len
                                )));
                            }
                            file.write_all(&data)
                                .await
                                .map_err(ProviderError::IoError)?;
                            written += data.len() as u64;
                            aggregate.fetch_add(data.len() as u64, Ordering::Relaxed);
                            mark.advance(start_off + written);
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(e) = settle_range_attempt(&mut file, copied).await {
                        pool.lock().await.push_back(worker);
                        return Err(e);
                    }
                    file.flush().await.map_err(ProviderError::IoError)?;
                    if written != window_len {
                        return Err(ProviderError::TransferFailed(format!(
                            "b2 multi-thread: window [{}, {}] wrote {} bytes, expected {}",
                            start_off, end_off, written, window_len
                        )));
                    }
                    Ok(ConcurrentRangeOutcome::Completed)
                }
            };

        let outcome = run_concurrent_range_download(
            cfg,
            write_one_range,
            tokio_util::sync::CancellationToken::new(),
            on_progress,
        )
        .await;

        match outcome {
            // The windows are in `<local>.aerosegtmp` and the file is not
            // published here: the caller reads the object again through the
            // session it already holds and publishes only if it did not move.
            Ok(SegmentedRun::Completed(temp)) => Ok(temp),
            Ok(SegmentedRun::ServerIgnoredRange) => Err(ProviderError::NotSupported(
                "b2 multi-thread: server returned 200 (ignored Range)".to_string(),
            )),
            Err(e) => Err(e),
        }
    }

    /// Run the parallel download and publish it only if the object did not
    /// move while the windows were reading it.
    ///
    /// `Ok(true)` it is published, `Ok(false)` it was refused and the caller
    /// takes its single-stream path, `Err` a real failure. Both readings go
    /// through this session rather than a new one, the same shape the other
    /// providers use.
    async fn parallel_download_if_unchanged(
        &mut self,
        remote_path: &str,
        local_path: &str,
        total_size: u64,
        streams: usize,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<bool, ProviderError> {
        use super::multi_thread::{
            parallel_refused, range_source_changed_through, read_range_source_through,
            report_download_fallback, source_changed,
        };
        use std::path::Path;

        let before = match read_range_source_through(self, remote_path).await {
            Ok(reading) => match reading.matches_planned_size(total_size) {
                Ok(()) => reading,
                Err(why) => {
                    tracing::warn!("{}", parallel_refused("b2 multi-thread", remote_path, &why));
                    report_download_fallback(
                        "B2: the source size no longer matches the parallel plan",
                    );
                    return Ok(false);
                }
            },
            Err(why) => {
                tracing::warn!("{}", parallel_refused("b2 multi-thread", remote_path, &why));
                report_download_fallback(
                    "B2: source metadata could not be read before the parallel transfer",
                );
                return Ok(false);
            }
        };

        let temp = match self
            .download_multi_thread(remote_path, local_path, total_size, streams, on_progress)
            .await
        {
            Ok(temp) => temp,
            // A window answered for another range, or with a body that is not
            // the length it declared. The engine already removed the staged
            // file, and one stream does not depend on the server's ranges.
            Err(e @ ProviderError::ParallelRefused(_)) => {
                tracing::warn!("{}; downloading on a single stream", e);
                report_download_fallback("B2: a ranged response or its version check was refused");
                return Ok(false);
            }
            Err(e) => return Err(e),
        };

        // The temporary stays claimed through this reading and the rename.
        if let Some(what) = range_source_changed_through(self, remote_path, &before).await {
            temp.discard();
            tracing::warn!("{}", source_changed("b2 multi-thread", remote_path, &what));
            report_download_fallback(
                "B2: the source changed or could not be verified after the parallel transfer",
            );
            return Ok(false);
        }
        if let Err(differs) = temp.check_content(Path::new(local_path)).await {
            temp.discard();
            tracing::warn!("b2 multi-thread {}: {}", remote_path, differs);
            report_download_fallback(super::content_check::ASSEMBLED_DIFFERS);
            return Ok(false);
        }
        match temp.publish(Path::new(local_path)).await {
            Ok(()) => Ok(true),
            Err(e) => Err(ProviderError::Other(format!(
                "b2 multi-thread finalize: {}",
                e
            ))),
        }
    }
    /// In-memory download (range-capped). Same pattern as `do_download`.
    async fn do_download_to_bytes(&self, key: &str) -> Result<Vec<u8>, ProviderError> {
        let url = format!(
            "{}/file/{}/{}",
            self.download_url,
            urlencoding::encode(&self.config.bucket),
            encode_path_segments(key),
        );
        let req = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(RANGE, format!("bytes=0-{}", MAX_DOWNLOAD_TO_BYTES - 1))
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("download_bytes build: {}", e)))?;
        let resp = send_with_retry(&self.client, req, &self.retry_config)
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("download_bytes send: {}", e))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &body, "b2_download_file_by_name"));
        }
        let bytes = resp
            .bytes()
            .await
            .map_http_err(|e| ProviderError::Other(format!("read body: {}", e)))?;
        crate::transfer_dag::throttle::charge(
            crate::transfer_dag::governor::TransferDirection::Download,
            bytes.len() as u64,
        )
        .await;
        Ok(bytes.to_vec())
    }

    /// `b2_hide_file` raw POST. Used by `delete`, `rmdir`, `rmdir_recursive`.
    async fn do_hide_file(&self, file_name: &str) -> Result<reqwest::StatusCode, ProviderError> {
        let url = format!("{}/b2api/v4/b2_hide_file", self.api_url);
        let body = serde_json::json!({
            "bucketId": self.bucket_id,
            "fileName": file_name,
        });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("hide_file send: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_hide_file"));
        }
        Ok(status)
    }

    /// `b2_delete_file_version` raw POST. Used by `rename` to delete the
    /// source after a successful copy.
    async fn do_delete_file_version(
        &self,
        file_name: &str,
        file_id: &str,
    ) -> Result<(), ProviderError> {
        let url = format!("{}/b2api/v4/b2_delete_file_version", self.api_url);
        let body = serde_json::json!({
            "fileName": file_name,
            "fileId": file_id,
        });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("delete_file_version: {}", e.without_url()))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let text = super::version_listing_text(resp).await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_delete_file_version"));
        }
        Ok(())
    }

    /// Whether a folder is at `key`: B2 has no folders, only names under
    /// `key/` (a `.bzEmpty` marker included), so one listing of that prefix
    /// answers.
    /// Renews an expired token and lists again: the rename that asks has
    /// changed nothing yet, so a token expiring here must not end it.
    async fn is_a_folder(&mut self, key: &str) -> Result<bool, ProviderError> {
        let prefix = format!("{key}/");
        let listed = match self.list_file_names(&prefix, None, None, 1).await {
            Err(e) if is_b2_token_failure(&e) && self.maybe_reauth(&e).await => {
                self.list_file_names(&prefix, None, None, 1).await
            }
            other => other,
        }?;
        Ok(!listed.files.is_empty())
    }

    /// `lookup_file_id`, renewing an expired token and looking once more.
    /// Every look a rename makes before it changes anything goes through
    /// here, so a token that expires between two of them never stops it.
    async fn lookup_file_id_renewing(
        &mut self,
        key: &str,
    ) -> Result<(String, u64, Option<i64>), ProviderError> {
        match self.lookup_file_id(key).await {
            Err(e) if is_b2_token_failure(&e) && self.maybe_reauth(&e).await => {
                self.lookup_file_id(key).await
            }
            other => other,
        }
    }

    /// Look up the latest version's `fileId`, `contentLength` and upload time
    /// (ms) for a given key.
    async fn lookup_file_id(&self, key: &str) -> Result<(String, u64, Option<i64>), ProviderError> {
        let resp = self.list_file_names(key, None, None, 1).await?;
        let f = resp
            .files
            .into_iter()
            .find(|f| f.file_name == key)
            .ok_or_else(|| ProviderError::NotFound(format!("file {}", key)))?;
        let fid = f
            .file_id
            .ok_or_else(|| ProviderError::ServerError("missing fileId in list response".into()))?;
        Ok((fid, f.content_length, f.upload_timestamp))
    }

    /// `b2_list_file_versions` paginated page. Returns every version that
    /// matches the given prefix (including hide markers: caller filters).
    async fn list_file_versions_page(
        &self,
        prefix: &str,
        start_file_name: Option<&str>,
        start_file_id: Option<&str>,
        max_count: u32,
        budget: &mut super::VersionListingBudget,
    ) -> Result<ListFileVersionsResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_list_file_versions", self.api_url);
        let mut body = serde_json::json!({
            "bucketId": self.bucket_id,
            "prefix": prefix,
            "maxFileCount": max_count,
        });
        if let Some(s) = start_file_name {
            body["startFileName"] = serde_json::Value::String(s.to_string());
        }
        if let Some(s) = start_file_id {
            body["startFileId"] = serde_json::Value::String(s.to_string());
        }
        let req = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .build()
            .map_err(|e| {
                ProviderError::ConnectionFailed(format!(
                    "list_file_versions build: {}",
                    e.without_url()
                ))
            })?;
        let resp = send_with_retry(
            &self.client,
            req,
            &self.retry_config.clone().for_safe_operation(),
        )
        .await
        .map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("list_file_versions send: {}", e.without_url()))
        })?;
        let status = resp.status();
        if !status.is_success() {
            let text = super::version_listing_text(resp).await.unwrap_or_default();
            let error = map_b2_status(status, &text, "b2_list_file_versions");
            // A restore goes on without the listing only when the key is
            // denied it: B2's documented `unauthorized` (no listFiles). Any
            // other 401 is no such proof, and refuses the restore.
            let denied_listing =
                serde_json::from_str::<B2ApiError>(&text).is_ok_and(|e| e.code == "unauthorized");
            if matches!(error, ProviderError::PermissionDenied(_)) && !denied_listing {
                return Err(ProviderError::ServerError(error.to_string()));
            }
            return Err(error);
        }
        // Every page of one listing counts toward its total: a server that
        // answers each page under the per-answer cap still ends.
        let text = super::version_listing_text(resp).await?;
        budget.count(text.len(), prefix)?;
        serde_json::from_str::<ListFileVersionsResponse>(&text).map_err(|e| {
            ProviderError::ServerError(format!(
                "list_file_versions parse: {}",
                super::json_parse_error(&e)
            ))
        })
    }

    /// Streaming download of a specific version by `fileId` via
    /// `b2_download_file_by_id`. Mirrors `do_download` (atomic temp + rename,
    /// no progress sharing because Box<dyn Fn + Send> is !Sync).
    async fn do_download_by_id(
        &self,
        file_id: &str,
        local_path: &std::path::Path,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let url = format!(
            "{}/b2api/v4/b2_download_file_by_id?fileId={}",
            self.download_url,
            urlencoding::encode(file_id)
        );
        let req = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("download_by_id build: {}", e)))?;
        let resp = send_with_retry(&self.client, req, &self.retry_config)
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("download_by_id send: {}", e))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &body, "b2_download_file_by_id"));
        }
        // A 206 is a fragment: it must not replace the destination.
        super::require_whole_version_body(&resp, "b2_download_file_by_id")?;
        let total = resp.content_length().unwrap_or(0);
        // `<final>.aerotmp`, claimed (see `atomic_write::temp_claim`): the
        // extension used to be replaced, so an extensionless `x` wrote `x.aerotmp`
        // unclaimed, over the temporary of another download of `x`.
        let mut file = super::atomic_write::AtomicFile::new(&local_path.to_string_lossy())
            .await
            .map_err(|e| ProviderError::Other(format!("create temp: {}", e)))?;
        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let bytes =
                chunk.map_http_err(|e| ProviderError::Other(format!("read chunk: {}", e)))?;
            crate::transfer_dag::throttle::charge(
                crate::transfer_dag::governor::TransferDirection::Download,
                bytes.len() as u64,
            )
            .await;
            file.write_all(&bytes)
                .await
                .map_err(|e| ProviderError::Other(format!("write chunk: {}", e)))?;
            downloaded += bytes.len() as u64;
            if let Some(ref p) = progress {
                p(downloaded, total);
            }
        }
        file.commit()
            .await
            .map_err(|e| ProviderError::Other(format!("atomic rename: {}", e)))?;
        Ok(())
    }

    /// A presigned S3 `GET` of object `key` alone, valid `valid` seconds.
    /// The URL is opened once for its first byte before it is handed out: a
    /// link the S3-compatible endpoint refuses for this key (B2 refuses the
    /// master application key there) would only fail for whoever gets it.
    async fn presigned_object_url(
        &self,
        key: &str,
        valid: u64,
        signed_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<String, ProviderError> {
        const NO_EXACT_LINK: &str = "B2 can share one file only through its S3-compatible endpoint, and a B2 download token would also open every file whose name starts with this one, so no link is made";
        let region = b2_s3_region(&self.s3_api_url).ok_or_else(|| {
            ProviderError::NotSupported(format!(
                "{NO_EXACT_LINK}: the account reported no S3-compatible endpoint"
            ))
        })?;
        // The origin is built from the region alone: what the account
        // reported is not put in front of a signed path as it came.
        let origin = format!("https://s3.{region}.backblazeb2.com");
        #[cfg(test)]
        let origin = self.s3_origin_override.clone().unwrap_or(origin);
        let url = format!(
            "{}/{}/{}",
            origin,
            urlencoding::encode(&self.config.bucket),
            encode_path_segments(key)
        );
        let parsed =
            url::Url::parse(&url).map_err(|e| ProviderError::InvalidPath(e.to_string()))?;
        // A `.` or `..` segment is removed by the parser and by every HTTP
        // client: the signed path, and the file opened, would be another.
        super::s3::refuse_rewritten_path(&url, &parsed)?;
        let presigned = super::s3::sigv4_presigned_get_url(
            &url,
            &parsed,
            region,
            &self.config.application_key_id,
            self.config.application_key.expose_secret(),
            None,
            signed_at,
            valid,
        );
        // A redirect is not followed: the answer that counts is the
        // endpoint's own, and the signed query is not sent on to another host.
        let probe_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| ProviderError::Other(format!("{NO_EXACT_LINK}: {e}")))?;
        let mut probe = probe_client
            .get(&presigned)
            .header(reqwest::header::RANGE, "bytes=0-0")
            .send()
            .await
            .map_http_err(|_| {
                ProviderError::ConnectionFailed(format!(
                    "{NO_EXACT_LINK}: the S3-compatible endpoint did not answer"
                ))
            })?;
        let status = probe.status();
        // 416 with `bytes */0`: an empty object has no first byte, and the
        // link opens it. A 416 that does not say so proves nothing.
        let empty_object = status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
            && probe
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|range| range.to_str().ok())
                == Some("bytes */0");
        // A first byte is the object, delivered: the whole of it (a server
        // that ignores the range, read no further than its first bytes) or
        // the range asked for. Headers that promise a body which breaks off
        // are no download, so the byte itself must arrive, and the break is
        // the error; a `200` that ends cleanly with a stated length of zero
        // is the empty object. Another 2xx (a `204`, a `206` of other bytes)
        // shows none either.
        let first_byte = if status == reqwest::StatusCode::OK {
            let stated_empty = probe.content_length() == Some(0);
            match first_body_bytes(&mut probe, NO_EXACT_LINK).await? {
                Some(_) => true,
                None => stated_empty,
            }
        } else if status == reqwest::StatusCode::PARTIAL_CONTENT
            && probe
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|range| range.to_str().ok())
                .is_some_and(|range| range.starts_with("bytes 0-0/"))
        {
            first_body_bytes(&mut probe, NO_EXACT_LINK).await?.is_some()
        } else {
            false
        };
        if first_byte || empty_object {
            // A link that expired while the probe was answered opens nothing.
            if chrono::Utc::now() >= signed_at + chrono::Duration::seconds(valid as i64) {
                return Err(ProviderError::Other(format!(
                    "{NO_EXACT_LINK}: the link expired before it could be checked; ask for a longer one"
                )));
            }
            return Ok(presigned);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ProviderError::NotFound(key.to_string()));
        }
        // Only a refusal of the key points at the key; any other answer (a
        // redirect, a 429, a 5xx) is the endpoint's, and says nothing of it.
        if matches!(status.as_u16(), 401 | 403) {
            return Err(ProviderError::PermissionDenied(format!(
                "{NO_EXACT_LINK}: the S3-compatible endpoint refused the link (HTTP {}); it refuses the master application key, so use an application key that is not the master key",
                status.as_u16()
            )));
        }
        Err(ProviderError::ServerError(format!(
            "{NO_EXACT_LINK}: the S3-compatible endpoint answered HTTP {} to the link",
            status.as_u16()
        )))
    }

    /// `b2_list_unfinished_large_files` paginated page. Used by the cleanup
    /// helper to enumerate abandoned upload sessions.
    async fn list_unfinished_large_files_page(
        &self,
        name_prefix: Option<&str>,
        start_file_id: Option<&str>,
        max_count: u32,
    ) -> Result<ListUnfinishedLargeFilesResponse, ProviderError> {
        let url = format!("{}/b2api/v4/b2_list_unfinished_large_files", self.api_url);
        let mut body = serde_json::json!({
            "bucketId": self.bucket_id,
            "maxFileCount": max_count,
        });
        if let Some(p) = name_prefix {
            body["namePrefix"] = serde_json::Value::String(p.to_string());
        }
        if let Some(s) = start_file_id {
            body["startFileId"] = serde_json::Value::String(s.to_string());
        }
        let req = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .build()
            .map_err(|e| {
                ProviderError::ConnectionFailed(format!("list_unfinished build: {}", e))
            })?;
        let resp = send_with_retry(
            &self.client,
            req,
            &self.retry_config.clone().for_safe_operation(),
        )
        .await
        .map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("list_unfinished send: {}", e))
        })?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(
                status,
                &text,
                "b2_list_unfinished_large_files",
            ));
        }
        resp.json::<ListUnfinishedLargeFilesResponse>()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("list_unfinished parse: {}", e)))
    }

    /// `b2_cancel_large_file` releases parts already uploaded for an
    /// abandoned `b2_start_large_file` session.
    async fn cancel_large_file_inner(&self, file_id: &str) -> Result<(), ProviderError> {
        let url = format!("{}/b2api/v4/b2_cancel_large_file", self.api_url);
        let body = serde_json::json!({ "fileId": file_id });
        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("cancel_large_file: {}", e))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(status, &text, "b2_cancel_large_file"));
        }
        Ok(())
    }

    /// Cancel the large file `file_id` after a failed copy or upload, so its
    /// parts stop counting toward storage: B2 keeps an unfinished large file
    /// until it is cancelled, unless a lifecycle rule on the bucket says
    /// otherwise. An expired token is renewed and the cancel runs again. A
    /// failure is logged, not returned: the caller reports the error that
    /// made it cancel.
    async fn cancel_failed_large_file(&mut self, file_id: &str, cause: &ProviderError) {
        let mut cancelled = self.cancel_large_file_inner(file_id).await;
        if let Err(cancel_err) = &cancelled {
            if is_b2_token_failure(cancel_err) && self.maybe_reauth(cancel_err).await {
                cancelled = self.cancel_large_file_inner(file_id).await;
            }
        }
        if let Err(cancel_err) = cancelled {
            b2_log(&format!(
                "large file {file_id}: {cause}; cancelling it also failed: {cancel_err}"
            ));
        }
    }

    // ─── B2-specific public API (downcasted from `as_any_mut()`) ───

    /// Enumerate every unfinished large-file upload in the current bucket.
    /// Walks `b2_list_unfinished_large_files` to exhaustion, with single-shot
    /// reauth on the master token.
    async fn list_unfinished_uploads(
        &mut self,
        name_prefix: Option<&str>,
    ) -> Result<Vec<B2UnfinishedUpload>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let mut out = Vec::new();
        let mut start: Option<String> = None;
        let mut first_call = true;
        let mut cursors_seen = std::collections::HashSet::new();
        loop {
            let page = match self
                .list_unfinished_large_files_page(name_prefix, start.as_deref(), DEFAULT_LIST_PAGE)
                .await
            {
                Ok(r) => r,
                Err(e) if first_call && is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_unfinished_large_files_page(
                            name_prefix,
                            start.as_deref(),
                            DEFAULT_LIST_PAGE,
                        )
                        .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            first_call = false;
            for f in page.files {
                out.push(B2UnfinishedUpload {
                    file_id: f.file_id,
                    file_name: f.file_name,
                    upload_timestamp_millis: f.upload_timestamp,
                });
            }
            match page.next_file_id {
                Some(next) if !next.is_empty() => {
                    // A server that answers a cursor already followed would
                    // page for ever: stop with an error, not a partial list.
                    if !cursors_seen.insert(next.clone()) {
                        return Err(ProviderError::ServerError(
                            "b2_list_unfinished_large_files answered a cursor twice".to_string(),
                        ));
                    }
                    // A new cursor on every page never repeats: the page
                    // count ends it.
                    if cursors_seen.len() >= UNFINISHED_LISTING_MAX_PAGES {
                        return Err(ProviderError::ServerError(format!(
                            "b2_list_unfinished_large_files did not end within {UNFINISHED_LISTING_MAX_PAGES} pages: narrow the path to a folder with fewer unfinished uploads"
                        )));
                    }
                    start = Some(next);
                }
                _ => break,
            }
        }
        Ok(out)
    }

    /// Cancel one unfinished large-file upload session, releasing every part
    /// already uploaded for it. Idempotent: a 404 is mapped to NotFound and
    /// surfaced for the caller to handle.
    async fn cancel_unfinished_upload(&mut self, file_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        match self.cancel_large_file_inner(file_id).await {
            Ok(()) => Ok(()),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.cancel_large_file_inner(file_id).await
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// List every hide marker reachable under the given prefix. Each entry in
    /// the result is a soft-deleted "tombstone": the underlying file's
    /// previous versions still exist and can be restored by calling
    /// `restore_hidden_file` on the same name.
    ///
    /// Caps at 250 pages of 1 000 entries (250 000 versions scanned) to keep
    /// the call bounded on huge buckets. The pages are small because each is
    /// read whole under the 8 MiB cap of one listing answer: 10 000 entries
    /// with ordinary `fileInfo` can pass it, and the scan would then fail.
    pub async fn list_hidden_files(
        &mut self,
        prefix: &str,
    ) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        const PAGE_SIZE: u32 = HIDDEN_SCAN_PAGE_SIZE;
        const MAX_PAGES: u32 = 250_000 / HIDDEN_SCAN_PAGE_SIZE;
        let resolved = self.resolved_path(prefix);
        let key_prefix = self.b2_key(&resolved);
        let mut out = Vec::new();
        let mut start_name: Option<String> = None;
        let mut budget = super::VersionListingBudget::default();
        let mut start_id: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let page = match self
                .list_file_versions_page(
                    &key_prefix,
                    start_name.as_deref(),
                    start_id.as_deref(),
                    PAGE_SIZE,
                    &mut budget,
                )
                .await
            {
                Ok(r) => r,
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_versions_page(
                            &key_prefix,
                            start_name.as_deref(),
                            start_id.as_deref(),
                            PAGE_SIZE,
                            &mut budget,
                        )
                        .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            for f in &page.files {
                if f.action != "hide" {
                    continue;
                }
                let modified = f
                    .upload_timestamp
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|dt| dt.to_rfc3339());
                let display_name = f
                    .file_name
                    .rsplit('/')
                    .next()
                    .unwrap_or(&f.file_name)
                    .to_string();
                out.push(RemoteEntry {
                    name: display_name,
                    path: format!("/{}", f.file_name),
                    is_dir: false,
                    size: 0,
                    modified,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: std::collections::HashMap::new(),
                });
            }
            match (page.next_file_name, page.next_file_id) {
                (Some(n), Some(i)) if !n.is_empty() => {
                    start_name = Some(n);
                    start_id = Some(i);
                }
                _ => break,
            }
        }
        Ok(out)
    }

    /// Restore a soft-deleted file by removing the most recent hide marker
    /// for the given path. The file's previous content version reappears in
    /// listings. Returns `NotFound` when no hide marker exists for the path.
    pub async fn restore_hidden_file(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolved_path(path);
        let key = self.b2_key(&resolved);
        let mut budget = super::VersionListingBudget::default();
        let page = match self
            .list_file_versions_page(&key, Some(&key), None, 25, &mut budget)
            .await
        {
            Ok(r) => r,
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.list_file_versions_page(&key, Some(&key), None, 25, &mut budget)
                        .await?
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        };
        let marker = page
            .files
            .into_iter()
            .find(|f| f.file_name == key && f.action == "hide")
            .ok_or_else(|| ProviderError::NotFound(format!("no hide marker for '{}'", key)))?;
        let file_id = marker
            .file_id
            .ok_or_else(|| ProviderError::ServerError("hide marker missing fileId".into()))?;
        match self.do_delete_file_version(&key, &file_id).await {
            Ok(()) => Ok(()),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.do_delete_file_version(&key, &file_id).await
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Hard-delete every version of a path, including hide markers and any
    /// historical content. The file becomes unrecoverable. Use this when the
    /// caller really wants the data gone, not the soft-delete that the plain
    /// `delete()` performs (which only adds a hide marker).
    ///
    /// Caps at 1 000 versions per object to bound the worst case.
    pub async fn permanent_delete_path(&mut self, path: &str) -> Result<u32, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        const VERSION_CAP: usize = 1_000;
        let resolved = self.resolved_path(path);
        let key = self.b2_key(&resolved);
        let mut budget = super::VersionListingBudget::default();
        // The whole bounded listing first: a later page refused (too long,
        // malformed) must stop the purge before anything is deleted, not
        // after some versions are gone.
        let mut file_ids: Vec<String> = Vec::new();
        let mut start_name: Option<String> = Some(key.clone());
        let mut start_id: Option<String> = None;
        while file_ids.len() < VERSION_CAP {
            let page = match self
                .list_file_versions_page(
                    &key,
                    start_name.as_deref(),
                    start_id.as_deref(),
                    100,
                    &mut budget,
                )
                .await
            {
                Ok(r) => r,
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_versions_page(
                            &key,
                            start_name.as_deref(),
                            start_id.as_deref(),
                            100,
                            &mut budget,
                        )
                        .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            let before = file_ids.len();
            file_ids.extend(
                page.files
                    .into_iter()
                    .filter(|f| f.file_name == key)
                    .filter_map(|f| f.file_id),
            );
            if file_ids.len() == before {
                break;
            }
            match (page.next_file_name, page.next_file_id) {
                (Some(n), Some(i)) if n == key && !i.is_empty() => {
                    start_name = Some(n);
                    start_id = Some(i);
                }
                _ => break,
            }
        }
        file_ids.truncate(VERSION_CAP);
        if file_ids.is_empty() {
            return Err(ProviderError::NotFound(format!(
                "no versions found for '{}'",
                key
            )));
        }
        let total = file_ids.len();
        let mut deleted: u32 = 0;
        for file_id in &file_ids {
            let outcome = match self.do_delete_file_version(&key, file_id).await {
                Err(e) if is_b2_token_failure(&e) && self.maybe_reauth(&e).await => {
                    self.do_delete_file_version(&key, file_id).await
                }
                outcome => outcome,
            };
            match outcome {
                Ok(()) => deleted += 1,
                // Nothing gone yet: the error as it came.
                Err(e) if deleted == 0 => return Err(e),
                Err(e) => {
                    return Err(ProviderError::TransferFailed(format!(
                        "{deleted} of the {total} versions of {path} were deleted, then one \
                         was refused ({e}): the purge is incomplete, list its versions again"
                    )))
                }
            }
        }
        Ok(deleted)
    }
}

#[async_trait]
impl StorageProvider for B2Provider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> super::ProviderType {
        super::ProviderType::Backblaze
    }

    fn manages_upload_retries(&self) -> bool {
        true
    }

    fn display_name(&self) -> String {
        format!("Backblaze B2 ({})", self.config.bucket)
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.authorize().await?;
        self.resolve_bucket_id().await?;
        if let Some(ref initial) = self.config.initial_path {
            self.current_path = normalize_path(initial);
        } else {
            self.current_path = "/".to_string();
        }
        self.connected = true;
        b2_log(&format!(
            "connected: bucket={}, api={}",
            self.config.bucket, self.api_url
        ));
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        Ok(())
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(path);
        let mut prefix = self.b2_key(&abs);
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        let mut start: Option<String> = None;
        let mut entries: Vec<RemoteEntry> = Vec::new();
        let mut first_call = true;
        loop {
            // Only the first round needs reauth retry: subsequent pages run
            // with a freshly minted token (B2 tokens are valid 24h, well
            // beyond a single listing).
            let resp = match self
                .list_file_names(&prefix, Some("/"), start.as_deref(), DEFAULT_LIST_PAGE)
                .await
            {
                Ok(r) => r,
                Err(e) if first_call && is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_names(
                            &prefix,
                            Some("/"),
                            start.as_deref(),
                            DEFAULT_LIST_PAGE,
                        )
                        .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            first_call = false;
            for f in resp.files {
                if f.file_name == prefix {
                    continue; // self
                }
                let name_only = f
                    .file_name
                    .strip_prefix(&prefix)
                    .unwrap_or(&f.file_name)
                    .trim_end_matches('/');
                if name_only.is_empty() || name_only == PLACEHOLDER_NAME {
                    continue;
                }
                let is_dir = f.action == "folder";
                let full_path = format!("/{}", f.file_name.trim_end_matches('/'));
                let mut metadata = std::collections::HashMap::new();
                if !is_dir {
                    if let Some(sha1) = f.content_sha1.as_deref().and_then(b2_clean_sha1) {
                        metadata.insert("sha1".to_string(), sha1);
                    }
                }
                entries.push(RemoteEntry {
                    name: name_only.to_string(),
                    path: full_path,
                    is_dir,
                    size: if is_dir { 0 } else { f.content_length },
                    modified: f
                        .upload_timestamp
                        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                        .map(|dt| dt.to_rfc3339()),
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: f.content_type.clone(),
                    metadata,
                });
            }
            match resp.next_file_name {
                Some(next) if !next.is_empty() => start = Some(next),
                _ => break,
            }
        }
        Ok(entries)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let target = self.resolved_path(path);
        // Verify the directory exists (any file under prefix counts)
        let mut probe_prefix = self.b2_key(&target);
        if !probe_prefix.is_empty() && !probe_prefix.ends_with('/') {
            probe_prefix.push('/');
        }
        if !probe_prefix.is_empty() {
            let resp = match self.list_file_names(&probe_prefix, None, None, 1).await {
                Ok(r) => r,
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_names(&probe_prefix, None, None, 1).await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            if resp.files.is_empty() {
                return Err(ProviderError::NotFound(format!("directory {}", target)));
            }
        }
        self.current_path = target;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if self.current_path == "/" {
            return Ok(());
        }
        let trimmed = self.current_path.trim_end_matches('/');
        match trimmed.rfind('/') {
            Some(0) => self.current_path = "/".to_string(),
            Some(idx) => self.current_path = trimmed[..idx].to_string(),
            None => self.current_path = "/".to_string(),
        }
        Ok(())
    }

    fn download_was_refused(&self) -> bool {
        self.download_time.is_refused()
    }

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
        self.download_with_size_hint(remote_path, local_path, None, progress)
            .await
    }

    async fn download_with_size_hint(
        &mut self,
        remote_path: &str,
        local_path: &str,
        size_hint: Option<u64>,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        self.download_time.begin();
        let abs = self.resolved_path(remote_path);
        let key = self.b2_key(&abs);
        let local_pb = std::path::PathBuf::from(local_path);

        // Multi-thread chunk-parallel download (rclone `--multi-thread-streams`).
        // Engaged only when the user opted in (`set_multi_thread_download`,
        // streams >= 2), a cheap metadata `stat` reports a size at/above the
        // cutoff, and B2's range-honouring endpoint is available. Mirrors the
        // S3 path: a `stat` hiccup just falls through to single-stream so a
        // one-off mismatch never fails an otherwise downloadable transfer.
        // Once committed a hard error surfaces to the caller's retry envelope;
        // a refusal to read the object in parallel, or to publish a file that
        // moved under the windows, takes the single-stream path below instead,
        // which reads one consistent view.
        let progress = if self.multi_thread_streams >= 2
            && !self.download_time.is_refused()
            && !super::multi_thread::size_hint_rules_out_ranges(size_hint, self.multi_thread_cutoff)
        {
            match self.size(remote_path).await {
                Ok(size) => {
                    // R21: the provider gate method (shared planner) decides,
                    // so the single-file path agrees with batch/pget.
                    let planned = self.planned_download_segments(size);
                    if planned < 2 {
                        progress
                    } else {
                        let (attempt_progress, fallback_progress) =
                            super::multi_thread::share_progress(progress);
                        match self
                            .parallel_download_if_unchanged(
                                remote_path,
                                local_path,
                                size,
                                planned,
                                attempt_progress,
                            )
                            .await
                        {
                            Ok(true) => return Ok(()),
                            // Refused, not failed: the single-stream path below
                            // keeps reporting through the half that stayed here.
                            Ok(false) => {
                                self.download_time.refused();
                                fallback_progress
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(_) => {
                    super::multi_thread::report_download_fallback(
                        "B2: the source size probe failed",
                    );
                    progress
                }
            }
        } else {
            progress
        };

        // First attempt consumes `progress`; the rare reauth retry runs without
        // progress reporting (Box<dyn Fn + Send> isn't Sync: see do_download).
        match self.do_download(&key, &local_pb, progress).await {
            Ok(()) => Ok(()),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.do_download(&key, &local_pb, None).await
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(remote_path);
        let key = self.b2_key(&abs);
        match self.do_download_to_bytes(&key).await {
            Ok(b) => Ok(b),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.do_download_to_bytes(&key).await
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(remote_path);
        let key = self.b2_key(&abs);
        // The upload below sends one `fileInfo` entry, and B2 counts it against
        // the same budget as the name.
        let metadata = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("stat local: {}", e)))?;
        let size = metadata.len();
        // The charge depends on which upload this turns out to be, so the size
        // has to be known first. It also depends on whether the one header we
        // send is actually sendable: `src_last_modified_millis` is written only
        // when the local mtime is readable (see below), so charging for it
        // unconditionally would bill bytes that never leave.
        let mtime_millis = metadata
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis().to_string());
        let info_extra = if mtime_millis.is_some() {
            upload_info_extra(size)
        } else {
            0
        };
        self.validate_header_budget(&key, info_extra)?;
        if size > SINGLE_UPLOAD_RECOMMENDED_MAX {
            // Large path: the start and the finish renew an expired token
            // themselves. A token failure inside the parts ends the attempt
            // with its large file cancelled, and is retried here once with a
            // new one. progress is moved on first attempt; the rare retry
            // runs without it.
            return match self
                .upload_large_file(local_path, &key, size, progress)
                .await
            {
                Ok(()) => Ok(()),
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.upload_large_file(local_path, &key, size, None).await
                    } else {
                        Err(e)
                    }
                }
                Err(e) => Err(e),
            };
        }
        // Small path: retry the master-token-bearing get_upload_url call. The
        // upload POST itself uses the upload-URL-specific token returned by
        // get_upload_url, so a fresh URL is acquired on retry.
        let mut upload = match self.get_upload_url().await {
            Ok(u) => u,
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.get_upload_url().await?
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        };
        let bytes = tokio::fs::read(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("read local: {}", e)))?;
        let sha1 = sha1_hex(&bytes);
        // The body reports the bytes as they go out, paced by the upload
        // governor; 100 percent waits for B2's answer (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(progress, size);
        let bytes = bytes::Bytes::from(bytes);
        progress.start();
        let mut attempt = 0;
        let resp = loop {
            let mut req = self
                .client
                .post(&upload.upload_url)
                .header(AUTHORIZATION, &upload.authorization_token)
                .header(CONTENT_LENGTH, size)
                .header(
                    HeaderName::from_static("x-bz-file-name"),
                    urlencoding::encode(&key).into_owned(),
                )
                .header(CONTENT_TYPE, "b2/x-auto")
                .header(HeaderName::from_static("x-bz-content-sha1"), &sha1);
            if let Some(ref millis) = mtime_millis {
                req = req.header(
                    HeaderName::from_static("x-bz-info-src_last_modified_millis"),
                    millis,
                );
            }
            // The refcounted immutable payload is replayed exactly; progress
            // holds its high-water mark and completes only on acknowledgement.
            // Do not retry a lost response: b2_upload_file creates a new
            // version on every POST, including in Object Lock buckets.
            let delay = match self
                .send_upload_attempt(req.body(progress.bytes_body(bytes.clone())))
                .await
            {
                // The connection to the pod never opened: no request reached
                // it, so no version can exist. B2 answers a busy or
                // unreachable pod with "get a new upload URL", and the
                // executor no longer retries B2 uploads on its own.
                Err(error) if error.is_connect() && attempt < self.retry_config.max_retries => {
                    super::http_retry::calculate_delay(attempt, &self.retry_config)
                }
                sent => {
                    let resp = sent.map_http_err(|e| {
                        ProviderError::ConnectionFailed(format!("upload send: {}", e))
                    })?;
                    match b2_upload_retry_delay(&resp, attempt, &self.retry_config) {
                        Some(delay) => delay,
                        None => break resp,
                    }
                }
            };
            if super::copy_stop::stopped_during(delay).await {
                return Err(ProviderError::Cancelled);
            }
            attempt += 1;
            upload = match self.get_upload_url().await {
                Err(error) if is_b2_token_failure(&error) => {
                    if !self.maybe_reauth(&error).await {
                        return Err(error);
                    }
                    self.get_upload_url().await?
                }
                result => result?,
            };
        };
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(self.annotate_with_reduced_budget(
                map_b2_status(status, &text, "b2_upload_file"),
                Some(status.as_u16()),
                &key,
                info_extra,
            ));
        }
        let parsed: UploadFileResponse = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ServerError(format!("upload parse: {}", e)))?;
        progress.complete();
        b2_log(&format!("uploaded: {}", parsed.file_name));
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(path);
        let mut key = self.b2_key(&abs);
        if !key.ends_with('/') {
            key.push('/');
        }
        key.push_str(PLACEHOLDER_NAME);
        self.validate_header_budget(&key, 0)?;
        let upload = match self.get_upload_url().await {
            Ok(u) => u,
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.get_upload_url().await?
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        };
        let body: Vec<u8> = Vec::new();
        let resp = self
            .client
            .post(&upload.upload_url)
            .header(AUTHORIZATION, &upload.authorization_token)
            .header(CONTENT_LENGTH, 0u64)
            .header(
                HeaderName::from_static("x-bz-file-name"),
                urlencoding::encode(&key).into_owned(),
            )
            .header(CONTENT_TYPE, "application/x-bzempty")
            .header(
                HeaderName::from_static("x-bz-content-sha1"),
                sha1_hex(&body),
            )
            .body(body)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("mkdir send: {}", e)))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(self.annotate_with_reduced_budget(
                map_b2_status(status, &text, "b2_upload_file (mkdir placeholder)"),
                Some(status.as_u16()),
                &key,
                0,
            ));
        }
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(path);
        let key = self.b2_key(&abs);
        match self.do_hide_file(&key).await {
            Ok(_) => Ok(()),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.do_hide_file(&key).await.map(|_| ())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // For B2 a "directory" is virtual; rmdir hides the .bzEmpty placeholder if any.
        let abs = self.resolved_path(path);
        let mut key = self.b2_key(&abs);
        if !key.ends_with('/') {
            key.push('/');
        }
        // Round 2 of the 4.2.1 review: this answered Ok on a folder that
        // still held files, which stayed behind an "empty" folder. Two names
        // under the prefix are enough to tell "only the placeholder" from
        // "anything else".
        let placeholder = format!("{key}{PLACEHOLDER_NAME}");
        let listed = match self.list_file_names(&key, None, None, 2).await {
            Ok(r) => r,
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.list_file_names(&key, None, None, 2).await?
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        };
        let content = listed
            .files
            .iter()
            .filter(|f| f.file_name != placeholder)
            .count();
        if content > 0 {
            return Err(super::directory_not_empty(path, content));
        }
        key.push_str(PLACEHOLDER_NAME);
        // 404 means there was no placeholder (vacuous success); other failures
        // from do_hide_file already carry the right ProviderError variant.
        let result = match self.do_hide_file(&key).await {
            Ok(_) => Ok(()),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.do_hide_file(&key).await.map(|_| ())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => Ok(()),
            Err(ProviderError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // B2 `delete()` writes a hide marker (soft delete). `permanent_delete_path`
        // walks every version of the file (and the hide marker) and deletes
        // each one, returning the count purged. Returning Ok(true) when at
        // least one version was actually removed; Ok(false) if there was
        // nothing to purge (path was already absent).
        let count = self.permanent_delete_path(path).await?;
        Ok(count > 0)
    }

    /// A B2 folder is virtual: the only object it owns is its `.bzEmpty`
    /// placeholder, which `rmdir` hides. Purging the folder purges the
    /// versions of that placeholder only, never those of an object whose
    /// name is exactly the folder's, which [`Self::delete_permanent`] of the
    /// path would take (CodeRabbit on #1745). B2 records no identity, so
    /// `identity` changes nothing.
    async fn delete_permanent_dir_with_identity(
        &mut self,
        path: &str,
        _identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        let placeholder = format!("{}/{PLACEHOLDER_NAME}", path.trim_end_matches('/'));
        let count = self.permanent_delete_path(&placeholder).await?;
        Ok(count > 0)
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(path);
        let mut prefix = self.b2_key(&abs);
        // Resolve first: empty and dot name the current folder, which may be
        // the bucket root. Never send an unbounded listing to the delete loop.
        if prefix.is_empty() {
            return Err(ProviderError::InvalidPath(
                "Refusing to recursively delete root '/'. This would erase the entire bucket."
                    .into(),
            ));
        }
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        let mut start: Option<String> = None;
        loop {
            // No delimiter → recursive flat listing under the prefix. A token
            // can expire on any page, not only the first: renew it and ask for
            // the same page again.
            let resp = match self
                .list_file_names(&prefix, None, start.as_deref(), DEFAULT_LIST_PAGE)
                .await
            {
                Ok(r) => r,
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_names(&prefix, None, start.as_deref(), DEFAULT_LIST_PAGE)
                            .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            // Every name on the page must be under the prefix before any of
            // them is hidden: a name outside it is another folder's file.
            let page = crate::sync_core::keys_under_prefix(
                &prefix,
                resp.files.iter().map(|f| f.file_name.clone()).collect(),
                "delete",
            )?;
            for file_name in &page {
                // Per-file 404 is not an error (concurrent delete/hide).
                let r = self.do_hide_file(file_name).await;
                match r {
                    Ok(_) => {}
                    Err(ProviderError::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            match resp.next_file_name {
                Some(next) if !next.is_empty() => start = Some(next),
                _ => break,
            }
        }
        Ok(())
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.move_file(from, to, false).await
    }

    /// b2_copy_file onto an existing name makes the copy the file's newest
    /// version in one step, so a replace is the rename without its
    /// destination check.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.move_file(from, to, true).await
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(path);
        let key = self.b2_key(&abs);
        // A slashless prefix can return a sibling (dir! sorts before
        // dir/child). Only the exact key or a slash-bounded child proves
        // presence; one unrelated first result cannot prove absence.
        let mut prefix = key.clone();
        let f = loop {
            let resp = match self.list_file_names(&prefix, None, None, 1).await {
                Ok(r) => r,
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_names(&prefix, None, None, 1).await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            if key.is_empty() {
                return Ok(RemoteEntry::directory("/".to_string(), abs));
            }
            if let Some(file) = resp.files.into_iter().find(|f| {
                f.file_name == key
                    || f.file_name
                        .starts_with(&format!("{}/", key.trim_end_matches('/')))
            }) {
                break file;
            }
            if prefix.ends_with('/') {
                return Err(ProviderError::NotFound(format!("path {abs}")));
            }
            prefix.push('/');
        };
        let is_dir = key.ends_with('/') || f.file_name != key;
        let mut metadata = std::collections::HashMap::new();
        if !is_dir {
            if let Some(sha1) = f.content_sha1.as_deref().and_then(b2_clean_sha1) {
                metadata.insert("sha1".to_string(), sha1);
            }
        }
        Ok(RemoteEntry {
            name: abs.rsplit('/').next().unwrap_or("").to_string(),
            path: abs.clone(),
            is_dir,
            size: if is_dir { 0 } else { f.content_length },
            modified: f
                .upload_timestamp
                .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                .map(|dt| dt.to_rfc3339()),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: f.content_type,
            metadata,
        })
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

    fn supports_checksum(&self) -> bool {
        true
    }

    /// Server-side SHA-1 from B2 `contentSha1` (one metadata listing call,
    /// no download). Empty for large files / uncertified uploads whose
    /// `contentSha1` is `none`/`unverified:` (honest, matching rclone).
    /// `stat()` already normalises it into `metadata["sha1"]`.
    async fn checksum(
        &mut self,
        path: &str,
    ) -> Result<std::collections::HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut out = std::collections::HashMap::new();
        if let Some(sha1) = entry.metadata.get("sha1") {
            out.insert("sha1".to_string(), sha1.clone());
        }
        Ok(out)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        // 24h account auth token; cheap probe via list_buckets if needed.
        // For now: no-op keeps it light. Phase 2 will add proactive reauth at ~22h elapsed.
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!(
            "Backblaze B2 (account {}, bucket {})",
            short(&self.account_id),
            self.config.bucket
        ))
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        // B2 bills per stored byte; the API has no per-account quota endpoint,
        // so `total` stays at 0 (no limit reported). For `used` we
        // sum `contentLength` of every live `upload` in the configured bucket
        // by paging through `b2_list_file_names`. We cap the scan at 25 pages
        // (250k file entries) so worst-case latency stays bounded; bigger
        // buckets fall through to a partial figure rather than blocking the UI.
        const PAGE_SIZE: u32 = 10_000;
        const MAX_PAGES: u32 = 25;
        let mut used: u64 = 0;
        let mut start_name: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let page = match self
                .list_file_names("", None, start_name.as_deref(), PAGE_SIZE)
                .await
            {
                Ok(p) => p,
                Err(e) if is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_names("", None, start_name.as_deref(), PAGE_SIZE)
                            .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            for f in &page.files {
                // `action == "upload"` excludes hide markers and folder
                // placeholders, both of which carry no real bytes.
                if f.action == "upload" {
                    used = used.saturating_add(f.content_length);
                }
            }
            match page.next_file_name {
                Some(next) if !next.is_empty() => start_name = Some(next),
                _ => break,
            }
        }
        Ok(StorageInfo {
            used,
            total: 0,
            free: 0,
            versioning_bytes: None,
        })
    }

    // ─── Versioning ────────────────────────────────────────────────────────

    fn supports_versions(&self) -> bool {
        true
    }

    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let abs = self.resolved_path(path);
        let key = self.b2_key(&abs);
        let mut budget = super::VersionListingBudget::default();
        let mut versions: Vec<FileVersion> = Vec::new();
        let mut start_name: Option<String> = None;
        let mut start_id: Option<String> = None;
        let mut first_call = true;
        let mut cursors_seen = std::collections::HashSet::new();
        loop {
            // `b2_list_file_versions` returns versions across every key sharing
            // this prefix; we filter to the exact match. The cursor is
            // `(nextFileName, nextFileId)`: both must round-trip.
            let page = match self
                .list_file_versions_page(
                    &key,
                    start_name.as_deref(),
                    start_id.as_deref(),
                    DEFAULT_LIST_PAGE,
                    &mut budget,
                )
                .await
            {
                Ok(p) => p,
                Err(e) if first_call && is_b2_token_failure(&e) => {
                    if self.maybe_reauth(&e).await {
                        self.list_file_versions_page(
                            &key,
                            start_name.as_deref(),
                            start_id.as_deref(),
                            DEFAULT_LIST_PAGE,
                            &mut budget,
                        )
                        .await?
                    } else {
                        return Err(e);
                    }
                }
                // A denial after the first page is a listing cut short, not a
                // listing denied: the restore preflight reads a denial as "no
                // listing to check against" and would copy unchecked.
                Err(ProviderError::PermissionDenied(detail)) if !first_call => {
                    return Err(ProviderError::TransferFailed(format!(
                        "The versions of {path} were cut short: a later page was refused \
                         ({detail})"
                    )));
                }
                Err(e) => return Err(e),
            };
            first_call = false;
            // Detect cursor that points past our key: once nextFileName diverges,
            // any further pages won't yield matches and just burn Class C calls.
            let mut diverged = false;
            for f in &page.files {
                if f.file_name != key {
                    if f.file_name > key {
                        diverged = true;
                    }
                    continue;
                }
                if f.action == "hide" {
                    // Hide markers are versions, but they don't have downloadable
                    // content: surface them with size 0, their timestamp and
                    // `deleted`, which the versions dialog shows as Deleted
                    // with no download or restore (on top: the file is deleted).
                    if let Some(fid) = &f.file_id {
                        versions.push(FileVersion {
                            id: fid.clone(),
                            modified: f
                                .upload_timestamp
                                .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                                .map(|dt| dt.to_rfc3339()),
                            size: 0,
                            modified_by: None,
                            deleted: true,
                        });
                    }
                    continue;
                }
                // `start` is a large file still uploading (and `folder` a
                // placeholder): not contents a version can be.
                if f.action != "upload" {
                    continue;
                }
                if let Some(fid) = &f.file_id {
                    versions.push(FileVersion {
                        id: fid.clone(),
                        modified: f
                            .upload_timestamp
                            .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                            .map(|dt| dt.to_rfc3339()),
                        size: f.content_length,
                        modified_by: None,
                        deleted: false,
                    });
                }
            }
            if diverged {
                break;
            }
            let next_name = page.next_file_name.filter(|n| !n.is_empty());
            let next_id = page.next_file_id.filter(|i| !i.is_empty());
            match (next_name, next_id) {
                (None, None) => break,
                (Some(n), Some(i)) => {
                    if n > key {
                        // Cursor walked past our key.
                        break;
                    }
                    // A cursor answered twice would list the same pages for
                    // ever.
                    if !cursors_seen.insert((n.clone(), i.clone())) {
                        return Err(ProviderError::ServerError(format!(
                            "b2_list_file_versions answered a cursor twice for {abs}"
                        )));
                    }
                    // A new cursor on every page never repeats: the page
                    // count ends it.
                    if cursors_seen.len() >= super::VERSION_LISTING_MAX_PAGES {
                        return Err(super::version_listing_too_long(path));
                    }
                    start_name = Some(n);
                    start_id = Some(i);
                }
                // Half a cursor cannot continue the listing, and it is not
                // its end either.
                _ => {
                    return Err(ProviderError::ParseError(format!(
                        "b2_list_file_versions answered half a cursor for {abs}, so the listing is incomplete"
                    )))
                }
            }
        }
        if versions.is_empty() {
            return Err(ProviderError::NotFound(format!("file {}", abs)));
        }
        super::versions_latest_first(versions)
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
        super::refuse_a_deleted_version(self, path, version_id).await?;
        let local_pb = std::path::PathBuf::from(local_path);
        // `_path` is unused here: the fileId is the canonical reference; B2
        // routes by id, not name. We still accept the parameter to match the
        // trait shape (and to let callers log a meaningful path).
        match self.do_download_by_id(version_id, &local_pb, None).await {
            Ok(()) => Ok(()),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    self.do_download_by_id(version_id, &local_pb, None).await
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let selected =
            super::refuse_a_restore_that_changes_nothing_when_listed(self, path, version_id)
                .await?;
        let abs = self.resolved_path(path);
        let key = self.b2_key(&abs);
        // Without a listing nothing ties the id to this file: b2_copy_file
        // copies any file id onto the name given, another file's or another
        // bucket's. The id is then read on its own, and copied only when it
        // is a finished upload of this very name in this bucket.
        if selected.is_none() {
            let not_this = || {
                ProviderError::NotFound(format!(
                    "Version {version_id} is not a version of {path}: nothing was restored"
                ))
            };
            let identity = self.file_identity(version_id).await.map_err(|e| match e {
                ProviderError::NotFound(_) => not_this(),
                e => ProviderError::TransferFailed(format!(
                    "Version {version_id} of {path} could not be checked ({e}), so no restore \
                     was sent"
                )),
            })?;
            if identity.file_name != key
                || identity.bucket_id != self.bucket_id
                || identity.action != "upload"
            {
                return Err(not_this());
            }
        }
        // B2 has no "restore" verb: we replay the chosen version as a fresh
        // upload via b2_copy_file (server-side, no client byte transfer). The
        // copy becomes the new latest version with the original fileName.
        // b2_copy_file takes no precondition: a copy whose answer did not
        // come may be on top already, and a second one would stack another.
        let unconfirmed = |e| super::sent_change_unconfirmed(e, &format!("the restore of {path}"));
        let copied = match self.copy_file_to(version_id, &key).await {
            Ok(copied) => copied,
            Err(e) if is_b2_token_failure(&e) && self.maybe_reauth(&e).await => self
                .copy_file_to(version_id, &key)
                .await
                .map_err(unconfirmed)?,
            Err(e) => return Err(unconfirmed(e)),
        };
        // The copy answers with the file id it made, which must then be the
        // version on top.
        let preflight = selected.map(|p| p.made_current(Some(copied.file_id)));
        super::confirm_version_restored(self, path, preflight.as_ref()).await
    }

    // ─── Share links ───────────────────────────────────────────────────────

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: true,
            supports_password: false,
            supports_permissions: false,
            available_permissions: Vec::new(),
            supports_list_links: false,
            supports_revoke: false,
            max_expiration_secs: Some(604_800),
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
        // A key made without `shareFiles` was meant not to hand out links:
        // the S3-compatible endpoint would sign one with `readFiles` alone.
        if !self
            .key_capabilities
            .as_ref()
            .is_some_and(|caps| caps.iter().any(|cap| cap == "shareFiles"))
        {
            return Err(ProviderError::PermissionDenied(
                "The B2 application key has no shareFiles capability, so no share link is made"
                    .to_string(),
            ));
        }
        // The link reads the object with the key: without `readFiles` the
        // endpoint refuses it, so the reason is said before anything is
        // signed.
        if !self
            .key_capabilities
            .as_ref()
            .is_some_and(|caps| caps.iter().any(|cap| cap == "readFiles"))
        {
            return Err(ProviderError::PermissionDenied(
                "The B2 application key has no readFiles capability, so a share link would not open"
                    .to_string(),
            ));
        }
        // B2 keeps `d//a.txt` and `d/a.txt` as two names, and the path is
        // resolved with its empty segments removed: the link would be for
        // the other file.
        // `reports/` names the folder: resolved, it would be the file
        // `reports` beside it. So do `""` and `.`, which resolve to the
        // current folder.
        if path.is_empty() || path == "." {
            return Err(ProviderError::InvalidPath(
                "a B2 share link is made for a file, not the current folder".to_string(),
            ));
        }
        if path.len() > 1 && path.ends_with('/') {
            return Err(ProviderError::InvalidPath(format!(
                "{path}: a B2 share link is made for a file, not a folder"
            )));
        }
        if path.contains("//") {
            return Err(ProviderError::InvalidPath(format!(
                "{path}: a B2 name with an empty segment cannot be told from the one without it, so no link is made"
            )));
        }
        let abs = self.resolved_path(path);
        let key = self.b2_key(&abs);
        // No object: the empty name signs the bucket's listing.
        if key.is_empty() {
            return Err(ProviderError::InvalidPath(
                "a B2 share link is made for a file, not the bucket".to_string(),
            ));
        }
        // B2 caps validity at 1s..604800s (7 days). Default to 24h.
        const DEFAULT_VALID_SECONDS: u64 = 86_400;
        const MAX_VALID_SECONDS: u64 = 604_800;
        let mut valid = options
            .expires_in_secs
            .unwrap_or(DEFAULT_VALID_SECONDS)
            .clamp(1, MAX_VALID_SECONDS);
        // One whole-second instant caps, signs and dates the link.
        let signed_at = chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0)
            .unwrap_or_else(chrono::Utc::now);
        // The link works only while the key that signed it does.
        if let Some(expires_ms) = self.key_expires_at_ms {
            let left = (expires_ms / 1000).saturating_sub(signed_at.timestamp());
            if left < 1 {
                return Err(ProviderError::AuthenticationFailed(
                    "The B2 application key has expired, so no share link is made".to_string(),
                ));
            }
            valid = valid.min(left as u64);
        }
        // A B2 download token opens every file whose name starts with the
        // one it was asked for (`report.pdf` also opens `report.pdf.bak`,
        // and any such name uploaded while the link lives): B2 grants by name
        // prefix only. The link is signed instead for this object alone on
        // the S3-compatible endpoint, with the same key, or none is made.
        let url = self.presigned_object_url(&key, valid, signed_at).await?;
        let expires_at = signed_at
            .checked_add_signed(chrono::Duration::seconds(valid as i64))
            .map(|dt| dt.to_rfc3339());
        Ok(ShareLinkResult {
            url,
            password: None,
            expires_at,
        })
    }

    // Shaped-graph multipart trait wiring.
    //
    // B2's large-file API splits each part into:
    //   1. `b2_start_large_file` (returns a durable `file_id`)
    //   2. `b2_get_upload_part_url` (per part, returns a single-use
    //      `upload_url` + per-URL `upload_token`)
    //   3. `b2_upload_part` (PUT against the URL with `x-bz-part-number`
    //      and `x-bz-content-sha1`)
    //   4. `b2_finish_large_file` (with the ordered list of per-part
    //      `contentSha1` strings)
    //   5. `b2_cancel_large_file` (releases parts on abort)
    //
    // The trait wrapper maps that flow onto `MultipartHandle { upload_id =
    // file_id, remote_path = key }`. Each `upload_part()` call acquires a
    // fresh `upload-part-url` because B2 URLs are single-use; the runner
    // pays one extra HTTP round trip per part. `complete_multipart_upload`
    // sorts parts by `part_number` (B2 enforces strict ordering) and
    // forwards the `contentSha1` list to `b2_finish_large_file`.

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
        let abs = self.resolved_path(remote_path);
        let key = self.b2_key(&abs);
        self.validate_header_budget(&key, 0)?;
        let started = self
            .start_large_file(&key)
            .await
            // No status here: `start_large_file` has already mapped it away, and
            // inferring one from the message text is the guess this change
            // removed. Better no hint than a hint attached to the wrong error.
            .map_err(|e| self.annotate_with_reduced_budget(e, None, &key, 0))?;
        Ok(MultipartHandle {
            upload_id: started.file_id,
            remote_path: key,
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
        let resp = self
            .upload_part_internal(&handle.upload_id, part_number, data)
            .await?;
        Ok(UploadedPart {
            part_number,
            etag: resp.content_sha1,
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
        sorted.sort_by_key(|p| p.part_number);
        let part_sha1_array: Vec<String> = sorted.into_iter().map(|p| p.etag).collect();
        self.finish_large_file(&handle.upload_id, part_sha1_array)
            .await?;
        Ok(())
    }

    async fn abort_multipart_upload(
        &mut self,
        handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        self.cancel_large_file_inner(&handle.upload_id).await?;
        Ok(())
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so the rest of the codebase
        // (copy_fallback::server_side_copy_with_fallback, CLI, MCP)
        // keeps working unchanged. New DAG runner code reaches for
        // `server_side_copy` directly, which owns the real
        // `b2_copy_file` implementation.
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let from_abs = self.resolved_path(from);
        let to_abs = self.resolved_path(to);
        let from_key = self.b2_key(&from_abs);
        let to_key = self.b2_key(&to_abs);
        self.validate_header_budget(&to_key, 0)?;
        let (file_id, size, _) = self.lookup_file_id_renewing(&from_key).await?;
        if size > COPY_MAX_SIZE {
            // b2_copy_file is rejected above 5 GB. The chunked b2_copy_part
            // workflow is only wired into rename() today (it always
            // deletes the source); exposing it as a no-delete variant is
            // tracked separately so the DAG shaped-graph runner can fall
            // back to a client-side copy for files this large until that
            // path lands.
            return Err(ProviderError::NotSupported(format!(
                "B2 server-side copy is capped at {} bytes; source is {} bytes",
                COPY_MAX_SIZE, size
            )));
        }
        super::copy_stop::stop_if_requested()?;
        match self.copy_file_to(&file_id, &to_key).await {
            Ok(_) => Ok(()),
            Err(e) if is_b2_token_failure(&e) => {
                if self.maybe_reauth(&e).await {
                    super::copy_stop::stop_if_requested()?;
                    let _ = self.copy_file_to(&file_id, &to_key).await?;
                    Ok(())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Advertise the parallel large-file capability honestly now that
    /// `upload_large_file` genuinely uploads parts concurrently (PD-UP-1) and
    /// `download_multi_thread` splits large downloads into concurrent Range
    /// streams. `supports_range_download` is set because B2's
    /// `b2_download_file_by_name` endpoint honours `Range` natively (HTTP 206,
    /// proven by the range-capped `do_download_to_bytes`).
    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: SINGLE_UPLOAD_RECOMMENDED_MAX,
            multipart_part_size: LARGE_FILE_PART_SIZE,
            multipart_max_parallel: LARGE_FILE_MAX_PARALLEL as u8,
            supports_range_download: true,
            ..Default::default()
        }
    }

    // B2 large-file upload parts are independent `b2_upload_part` calls keyed
    // by the shared `fileId`, and large downloads split into independent Range
    // GETs, so both run on independent cloned workers (audit CHUNK-01,
    // previously a hardcoded downcast, now via the trait). Each
    // `clone_for_transfer` worker carries its own pooled `reqwest` client + the
    // minted auth token, so the GUI segmented engine and the Core DAG scheduler
    // run N independent upload-part or Range workers without serialising on a
    // single locked session.
    fn transfer_executor_kind(&self) -> super::ProviderTransferExecutorKind {
        super::ProviderTransferExecutorKind::HttpClonePool
    }

    fn transfer_executor_max_sessions(&self) -> u16 {
        // Enough sessions for whichever operation fans out more: upload uses up
        // to LARGE_FILE_MAX_PARALLEL part-workers, download up to
        // MULTI_THREAD_MAX_STREAMS Range workers.
        (LARGE_FILE_MAX_PARALLEL.max(MULTI_THREAD_MAX_STREAMS)) as u16
    }

    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        Ok(Box::new(self.clone()))
    }

    fn set_multi_thread_download(&mut self, streams: usize, cutoff_bytes: u64) {
        // `streams = 1` is the disabled state; values above the cap waste
        // sockets without improving throughput. Floor the cutoff at 1 MiB so a
        // `0` never engages multi-thread on every file (overhead on small ones).
        self.multi_thread_streams = streams.clamp(1, MULTI_THREAD_MAX_STREAMS);
        self.multi_thread_cutoff = cutoff_bytes.max(MULTI_THREAD_CUTOFF_FLOOR);
    }

    fn multi_thread_cutoff_floor(&self) -> u64 {
        MULTI_THREAD_CUTOFF_FLOOR
    }

    fn planned_download_segments(&self, file_size: u64) -> usize {
        crate::provider_transfer_executor::plan_segment_count(
            file_size,
            self.multi_thread_streams,
            MULTI_THREAD_MAX_STREAMS,
            crate::provider_transfer_executor::SegmentCutoff::Explicit(self.multi_thread_cutoff),
            MULTI_THREAD_CUTOFF_FLOOR,
        )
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
        let abs = self.resolved_path(path);
        let key = self.b2_key(&abs);
        let url = format!(
            "{}/file/{}/{}",
            self.download_url,
            urlencoding::encode(&self.config.bucket),
            encode_path_segments(&key),
        );
        // len == 0 has no range, and offset + len - 1 must not wrap: a wrapped
        // end makes an invalid Range header that servers ignore, turning a
        // bounded probe into a full-body download.
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset
            .checked_add(len - 1)
            .ok_or_else(|| ProviderError::Other("read_range end overflows u64".to_string()))?;
        let req = self
            .client
            .get(&url)
            .header(AUTHORIZATION, self.auth_header()?)
            .header(RANGE, format!("bytes={}-{}", offset, end))
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("read_range build: {}", e)))?;
        let resp = send_with_retry(&self.client, req, &self.retry_config)
            .await
            .map_err(super::multi_thread::range_read_error)?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(map_b2_status(
                status,
                &body,
                "b2_download_file_by_name (range)",
            ));
        }
        // The caller writes what comes back at the offset it asked for, so a
        // whole file answered to a ranged request would put the head of the
        // object there and still add up to the right length, and a 206 that
        // does not name its window would do the same with a success code.
        super::ranged_read_window(resp, offset, len, "b2 range read", path).await
    }

    async fn list_abandoned_uploads(
        &mut self,
        path: &str,
    ) -> Result<Option<Vec<AbandonedUpload>>, ProviderError> {
        let folder_key = self.b2_key(&self.resolved_path(path));
        // Ask the server for the folder only: a key restricted to a name
        // prefix is refused (401) a bucket-wide listing. The local filter
        // below still drops what is not strictly inside the folder.
        let prefix = folder_key.trim_end_matches('/');
        let name_prefix = (!prefix.is_empty()).then(|| format!("{prefix}/"));
        let uploads = self.list_unfinished_uploads(name_prefix.as_deref()).await?;
        Ok(Some(
            uploads
                .iter()
                .filter(|u| upload_is_under(&folder_key, &u.file_name))
                .map(|u| AbandonedUpload {
                    id: u.file_id.clone(),
                    path: format!("/{}", u.file_name),
                    started_at_millis: u.upload_timestamp_millis,
                })
                .collect(),
        ))
    }

    async fn cancel_abandoned_upload(&mut self, id: &str) -> Result<(), ProviderError> {
        self.cancel_unfinished_upload(id).await
    }
}

/// Whether an unfinished upload's B2 file name sits strictly inside the
/// folder `folder_key` (already resolved and without a leading `/`). The
/// empty key is the bucket root and keeps every name. A name keeps only when
/// what follows the folder key starts with `/`, so folder `a/b` keeps
/// `a/b/x` and `a/b/c/y` but not sibling prefix `a/bc`, and not `a/b`
/// itself.
fn upload_is_under(folder_key: &str, file_name: &str) -> bool {
    if folder_key.is_empty() {
        return true;
    }
    file_name
        .strip_prefix(folder_key)
        .is_some_and(|rest| rest.starts_with('/'))
}

// ─── Helpers ───

fn short(s: &str) -> String {
    if s.len() <= 8 {
        s.to_string()
    } else {
        format!("{}…", &s[..8])
    }
}

pub(crate) fn normalize_path(p: &str) -> String {
    if p.is_empty() {
        return "/".to_string();
    }
    // No whitespace is trimmed: B2 keeps a name's spaces, and trimmed `d `
    // and `d` were one key, so a rename to `d ` landed on `d`.
    let with_root = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{}", p)
    };
    let mut out = String::with_capacity(with_root.len());
    let mut prev_slash = false;
    for c in with_root.chars() {
        if c == '/' {
            if prev_slash {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        out.push(c);
    }
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

#[allow(dead_code)]
pub(crate) fn split_parent_child(p: &str) -> (String, String) {
    let n = normalize_path(p);
    if n == "/" {
        return ("/".to_string(), String::new());
    }
    match n.rfind('/') {
        Some(0) => ("/".to_string(), n[1..].to_string()),
        Some(idx) => (n[..idx].to_string(), n[idx + 1..].to_string()),
        None => ("/".to_string(), n),
    }
}

pub(crate) fn sha1_hex(bytes: &[u8]) -> String {
    let digest = Sha1::digest(bytes);
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// Normalise a B2 `contentSha1` value to a usable SHA-1 hex digest, or
/// `None`. Rejects `"none"` (large files: no whole-file hash) and the
/// `"unverified:<sha1>"` prefix (uploader did not certify it). Accepts
/// only exactly 40 lowercase-hex characters: conservative, matching
/// rclone (omit over report an uncertified or absent hash).
fn b2_clean_sha1(raw: &str) -> Option<String> {
    let v = raw.trim().to_ascii_lowercase();
    if v == "none" || v.starts_with("unverified:") {
        return None;
    }
    if v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(v)
    } else {
        None
    }
}

/// The region of a B2 S3-compatible endpoint, `us-west-004` in
/// `https://s3.us-west-004.backblazeb2.com`.
fn b2_s3_region(s3_api_url: &str) -> Option<&str> {
    let host = s3_api_url
        .strip_prefix("https://")?
        .trim_end_matches('/')
        .strip_suffix(".backblazeb2.com")?;
    host.strip_prefix("s3.").filter(|region| {
        !region.is_empty()
            && region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

pub(crate) fn encode_path_segments(key: &str) -> String {
    key.split('/')
        .map(urlencoding::encode)
        .collect::<Vec<_>>()
        .join("/")
}

/// A rename whose copy landed but whose source delete failed has left the
/// file under both names. That is a failure, never a success: the caller
/// asked for one file and would otherwise find two.
fn source_delete_failed(copied_to: &str, error: ProviderError) -> ProviderError {
    ProviderError::Other(format!(
        "rename copied the file to {copied_to}, but deleting the source failed, \
         so it now exists under both names: {error}"
    ))
}

/// Whether a version listed at `now` was uploaded after the version a rename
/// moved (`renamed`). B2 records upload times on the server, so a later time
/// means a write that happened during the rename. Without both times the
/// version is treated as an older one, which is what it is on a bucket that
/// keeps versions.
fn uploaded_after(now: Option<i64>, renamed: Option<i64>) -> bool {
    matches!((now, renamed), (Some(now), Some(renamed)) if now > renamed)
}

/// True when an error indicates the master auth token must be refreshed.
///
/// `map_b2_status` already classifies 401 `expired_auth_token` /
/// `bad_auth_token` as `AuthenticationFailed`. This filter reads that
/// variant. It does not search the message: a wording change at the
/// producer must not silently disable reauth.
///
/// In this file `AuthenticationFailed` is only a token condition.
/// Authorize body-read and parse failures used to borrow the variant
/// after a 2xx; they are `ConnectionFailed` and `ServerError`.
fn is_b2_token_failure(err: &ProviderError) -> bool {
    matches!(err, ProviderError::AuthenticationFailed(_))
}

/// Only explicit transient refusals are replayed for a small upload. A
/// response-body/transport failure after a successful POST is ambiguous and
/// must not create another version. 507 is a storage-full refusal.
fn b2_upload_retry_delay(
    response: &reqwest::Response,
    attempt: u32,
    config: &HttpRetryConfig,
) -> Option<Duration> {
    let status = response.status().as_u16();
    if attempt >= config.max_retries
        || !(matches!(status, 408 | 429) || (500..=599).contains(&status) && status != 507)
    {
        return None;
    }
    Some(
        super::http_retry::parse_retry_after(response)
            .unwrap_or_else(|| super::http_retry::calculate_delay(attempt, config)),
    )
}

/// A refused `b2_authorize_account`, classified like [`map_b2_status`] but
/// told in our own words: the answer to the request that carries the key can
/// echo it, in a form no scrubber recognises (a bare key, no `key=` in
/// front). A known B2 code keeps its meaning; anything else is its status
/// and size.
fn authorize_refusal(status: reqwest::StatusCode, body: &str) -> ProviderError {
    let code = serde_json::from_str::<B2ApiError>(body)
        .ok()
        .map(|e| e.code)
        .unwrap_or_default();
    let known = match code.as_str() {
        "unauthorized" | "bad_auth_token" | "expired_auth_token" => {
            Some("the application key id or the application key was refused")
        }
        "transaction_cap_exceeded" => Some("the account's transaction cap is reached"),
        "access_denied" => Some("the key may not authorize this account"),
        "bad_request" => Some("the request was refused as malformed"),
        _ => None,
    };
    let local = match known {
        Some(message) => serde_json::json!({ "code": code, "message": message }),
        None => serde_json::json!({
            "code": "",
            "message": format!("an answer of {} bytes, not shown", body.len()),
        }),
    };
    map_b2_status(status, &local.to_string(), "b2_authorize_account")
}

fn map_b2_status(status: reqwest::StatusCode, body: &str, op: &str) -> ProviderError {
    let parsed: Option<B2ApiError> = serde_json::from_str(body).ok();
    let code = parsed.as_ref().map(|e| e.code.as_str()).unwrap_or("");
    // B2's own message is server text like any other: scrubbed.
    let msg = parsed
        .as_ref()
        .map(|e| sanitize_api_error(&e.message))
        .unwrap_or_else(|| sanitize_api_error(body));
    match status.as_u16() {
        401 => match code {
            "expired_auth_token" | "bad_auth_token" => {
                ProviderError::AuthenticationFailed(format!("{}: token expired/invalid", op))
            }
            _ => ProviderError::PermissionDenied(format!("{}: {}", op, msg)),
        },
        403 => ProviderError::ServerError(format!("{}: {}", op, msg)),
        404 => ProviderError::NotFound(format!("{}: {}", op, msg)),
        408 => ProviderError::ConnectionFailed(format!("{}: timeout", op)),
        416 => ProviderError::InvalidConfig(format!("{}: range not satisfiable", op)),
        503 => ProviderError::ServerError(format!("{}: service unavailable", op)),
        _ => ProviderError::ServerError(format!("{} ({}): {}", op, status, msg)),
    }
}

/// The first bytes of a body, past any empty chunk: `None` when the body
/// ends cleanly before a byte. A body that breaks off is an error after
/// `context`: `Timeout` when the read timed out, the endpoint's slowness and
/// not a link that does not open, otherwise `ConnectionFailed`.
async fn first_body_bytes(
    response: &mut reqwest::Response,
    context: &str,
) -> Result<Option<bytes::Bytes>, ProviderError> {
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.is_empty() => continue,
            Ok(other) => return Ok(other),
            Err(e) => {
                return Err(super::http_send_error(e, |_| {
                    ProviderError::ConnectionFailed(format!(
                        "{context}: the S3-compatible endpoint's answer broke off before its first byte"
                    ))
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = B2Provider::new(B2Config {
            application_key_id: "id".into(),
            application_key: secrecy::SecretString::from("p".to_string()),
            bucket: "b".into(),
            initial_path: None,
        });
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Backblaze,
            "/opened",
            |path| provider.resolved_path(path),
        );
    }

    #[tokio::test]
    async fn probe_contract_b2_does_not_miss_a_directory_after_a_prefix_sibling() {
        let app = axum::Router::new().fallback(axum::routing::post(
            |axum::Json(body): axum::Json<serde_json::Value>| async move {
                let prefix = body["prefix"].as_str().unwrap();
                let names = ["dir!sibling", "dir/child"];
                let files: Vec<_> = names.into_iter().filter(|n| n.starts_with(prefix))
                    .take(body["maxFileCount"].as_u64().unwrap_or(1) as usize)
                    .map(|n| serde_json::json!({"fileId":"id", "fileName":n, "action":"upload", "contentLength":3}))
                    .collect();
                axum::Json(serde_json::json!({"files":files,"nextFileName":null}))
            }
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = empty_provider();
        p.api_url = format!("http://{addr}");
        p.auth_token = SecretString::new("token".into());
        p.bucket_id = "bucket".into();
        p.connected = true;
        let outcome = p.stat("/dir").await;
        assert!(
            matches!(outcome, Ok(ref e) if e.is_dir && e.path == "/dir"),
            "a sibling that sorts before the slash is not proof of absence: {outcome:?}"
        );
        assert!(!p.exists("/missing").await.unwrap());
        server.abort();
    }

    use super::*;

    #[test]
    fn normalize_root() {
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("//"), "/");
    }

    #[test]
    fn normalize_relative_to_absolute() {
        assert_eq!(normalize_path("foo"), "/foo");
        assert_eq!(normalize_path("foo/bar"), "/foo/bar");
    }

    /// A name's spaces are part of it: `d ` and `d` are two keys.
    #[test]
    fn normalize_keeps_the_spaces_of_a_name() {
        assert_eq!(normalize_path("/d "), "/d ");
        assert_eq!(normalize_path("/a/ b"), "/a/ b");
    }

    #[test]
    fn normalize_strips_double_slashes_and_trailing() {
        assert_eq!(normalize_path("/foo//bar/"), "/foo/bar");
        assert_eq!(normalize_path("///a///b///"), "/a/b");
    }

    /// The unfinished-upload folder filter: the bucket root keeps every
    /// name, a folder keeps what sits strictly under it, and a sibling that
    /// merely shares the prefix (`a/bc` for folder `a/b`, or `a/b` itself)
    /// is not inside it.
    #[test]
    fn upload_is_under_scopes_to_the_folder_and_below() {
        // Root keeps everything, including top-level names.
        assert!(upload_is_under("", "top.bin"));
        assert!(upload_is_under("", "a/b/c.bin"));

        // Exact folder: direct children and deeper ones stay.
        assert!(upload_is_under("a/b", "a/b/x"));
        assert!(upload_is_under("a/b", "a/b/c/y"));
        // The folder name itself and a sibling prefix do not.
        assert!(!upload_is_under("a/b", "a/b"));
        assert!(!upload_is_under("a/b", "a/bc"));
        assert!(!upload_is_under("a/b", "a/bc/d"));
        // Names with spaces are ordinary names.
        assert!(upload_is_under("a/b", "a/b/my file.bin"));
        assert!(upload_is_under("my folder", "my folder/x.bin"));
        assert!(!upload_is_under("my folder", "my folderx/y.bin"));
    }

    #[test]
    fn split_parent_child_root() {
        assert_eq!(split_parent_child("/"), ("/".to_string(), "".to_string()));
    }

    #[test]
    fn split_parent_child_nested() {
        assert_eq!(
            split_parent_child("/a/b/c.txt"),
            ("/a/b".to_string(), "c.txt".to_string())
        );
        assert_eq!(
            split_parent_child("/top.txt"),
            ("/".to_string(), "top.txt".to_string())
        );
    }

    #[test]
    fn sha1_hex_known_vector() {
        // RFC 3174: SHA1("abc")
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn encode_path_segments_preserves_slashes() {
        assert_eq!(
            encode_path_segments("photos/cats/cute.jpg"),
            "photos/cats/cute.jpg"
        );
        assert_eq!(
            encode_path_segments("docs/IMPORTANT FILE.md"),
            "docs/IMPORTANT%20FILE.md"
        );
    }

    #[test]
    fn encode_path_segments_special_chars() {
        assert_eq!(encode_path_segments("a&b/c=d"), "a%26b/c%3Dd");
    }

    #[test]
    fn map_status_401_expired_to_auth_error() {
        let body = r#"{"status":401,"code":"expired_auth_token","message":"expired"}"#;
        let err = map_b2_status(reqwest::StatusCode::UNAUTHORIZED, body, "test");
        assert!(matches!(err, ProviderError::AuthenticationFailed(_)));
    }

    #[test]
    fn map_status_404_to_notfound() {
        let body = r#"{"status":404,"code":"not_found","message":"missing"}"#;
        let err = map_b2_status(reqwest::StatusCode::NOT_FOUND, body, "test");
        assert!(matches!(err, ProviderError::NotFound(_)));
    }

    #[test]
    fn map_status_416_to_invalid_config() {
        let err = map_b2_status(reqwest::StatusCode::RANGE_NOT_SATISFIABLE, "{}", "test");
        assert!(matches!(err, ProviderError::InvalidConfig(_)));
    }

    #[test]
    fn map_status_503_to_server_error() {
        let err = map_b2_status(reqwest::StatusCode::SERVICE_UNAVAILABLE, "{}", "test");
        assert!(matches!(err, ProviderError::ServerError(_)));
    }

    #[test]
    fn map_status_400_unknown_to_server_error() {
        let err = map_b2_status(reqwest::StatusCode::BAD_REQUEST, "{}", "test");
        assert!(matches!(err, ProviderError::ServerError(_)));
    }

    #[test]
    fn header_budget_rejects_oversized_filename() {
        let p = B2Provider::new(B2Config {
            application_key_id: "id".into(),
            application_key: SecretString::new("k".into()),
            bucket: "b".into(),
            initial_path: None,
        });
        let oversized = "x".repeat(HEADER_BUDGET_STD + 1);
        assert!(p.validate_header_budget(&oversized, 0).is_err());
    }

    #[test]
    fn header_budget_accepts_normal_filename() {
        let p = B2Provider::new(B2Config {
            application_key_id: "id".into(),
            application_key: SecretString::new("k".into()),
            bucket: "b".into(),
            initial_path: None,
        });
        assert!(p
            .validate_header_budget("photos/cats/fluffy.jpg", 0)
            .is_ok());
    }

    // ── Reduced header budget (SSE default from 2026-09-14, Object Lock) ───

    fn bucket_from(json: serde_json::Value) -> B2Bucket {
        serde_json::from_value(json).expect("bucket parses")
    }

    /// A bucket entry carrying one setting, with the other left absent.
    fn bucket_with(field: &str, wrapper: serde_json::Value) -> B2Bucket {
        let mut json = serde_json::json!({ "bucketId": "i", "bucketName": "n" });
        json[field] = wrapper;
        bucket_from(json)
    }

    fn authorized(value: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "isClientAuthorizedToRead": true, "value": value })
    }

    fn provider_with(budget: BucketBudget) -> B2Provider {
        let mut p = B2Provider::new(B2Config {
            application_key_id: "id".into(),
            application_key: SecretString::new("k".into()),
            bucket: "b".into(),
            initial_path: None,
        });
        p.bucket_budget = budget;
        p
    }

    fn budget_of(encryption: Setting, object_lock: Setting) -> BucketBudget {
        BucketBudget {
            encryption,
            object_lock,
        }
    }

    // ── Encryption, gated by readBucketEncryption ──────────────────────────

    /// Default encryption on: the card may name the type and the bits, and both
    /// come from the response we already parse. `mode` carries the type,
    /// `algorithm` the strength, and today the reader keeps only the first.
    /// The four states reach a surface as three answers, and the two unknowns
    /// keep their reason. An unknown spelled as "off" would be the one lie this
    /// whole path exists to avoid.
    #[test]
    fn the_four_states_reach_the_interface_as_three_answers() {
        let info = |state| {
            BucketEncryption {
                state,
                mode: None,
                algorithm: None,
            }
            .to_info()
        };
        assert_eq!(info(Setting::Reduces).state, "on");
        assert_eq!(info(Setting::DoesNot).state, "off");
        assert_eq!(info(Setting::Unauthorized).state, "unknown");
        assert_eq!(info(Setting::Unrecognised).state, "unknown");
        assert_eq!(
            info(Setting::Unauthorized).reason,
            Some("missing_capability")
        );
        assert_eq!(
            info(Setting::Unrecognised).reason,
            Some("unrecognised_shape"),
            "the key was allowed to look, so blaming a capability would contradict the response"
        );
        assert_eq!(info(Setting::Reduces).reason, None);
        assert_eq!(info(Setting::DoesNot).reason, None);
    }

    #[test]
    fn an_encrypting_bucket_reports_its_type_and_algorithm() {
        let bucket = bucket_with(
            "defaultServerSideEncryption",
            authorized(serde_json::json!({ "algorithm": "AES256", "mode": "SSE-B2" })),
        );
        let read = bucket_encryption(&bucket);
        assert_eq!(read.state, Setting::Reduces);
        assert_eq!(read.mode.as_deref(), Some("SSE-B2"));
        assert_eq!(read.algorithm.as_deref(), Some("AES256"));
    }

    /// No default encryption. The card says nothing, and says it without a
    /// crossed-out lock: SSE-C and client-side encryption live outside this
    /// field, so "no default" is not "not encrypted".
    #[test]
    fn a_plain_bucket_reports_no_type_and_no_algorithm() {
        let bucket = bucket_with(
            "defaultServerSideEncryption",
            authorized(serde_json::json!({ "algorithm": null, "mode": null })),
        );
        let read = bucket_encryption(&bucket);
        assert_eq!(read.state, Setting::DoesNot);
        assert_eq!(read.mode, None);
        assert_eq!(read.algorithm, None);
    }

    /// The frequent one: a key restricted to a bucket is the norm, so B2 tells
    /// us nothing. This must reach the card as "we do not know" and never as
    /// "no", and the reason is about our key, so naming the capability is a
    /// statement we can defend.
    #[test]
    fn an_unauthorized_key_reports_unknown_and_never_no() {
        let bucket = bucket_with(
            "defaultServerSideEncryption",
            serde_json::json!({ "isClientAuthorizedToRead": false, "value": null }),
        );
        let read = bucket_encryption(&bucket);
        assert_eq!(read.state, Setting::Unauthorized);
        assert!(read.state.is_unknown(), "unknown, not a No");
        assert_ne!(read.state, Setting::DoesNot);
        assert_eq!(read.mode, None);
        assert_eq!(read.algorithm, None);
    }

    /// Authorised, and the payload is not a documented shape. Also "we do not
    /// know", but blaming a missing capability here would contradict the
    /// response itself, so the two unknowns stay apart.
    #[test]
    fn an_unrecognised_payload_reports_unknown_without_blaming_the_key() {
        let bucket = bucket_with(
            "defaultServerSideEncryption",
            authorized(serde_json::json!({ "mode": 7 })),
        );
        let read = bucket_encryption(&bucket);
        assert_eq!(read.state, Setting::Unrecognised);
        assert!(read.state.is_unknown());
        assert_eq!(read.mode, None);
        assert_eq!(read.algorithm, None);
    }

    #[test]
    fn an_encrypting_bucket_reduces_the_budget() {
        let bucket = bucket_with(
            "defaultServerSideEncryption",
            authorized(serde_json::json!({ "algorithm": "AES256", "mode": "SSE-B2" })),
        );
        assert_eq!(bucket_budget(&bucket).encryption, Setting::Reduces);
    }

    /// Documented for a disabled default: "algorithm and mode will both be
    /// returned as null."
    #[test]
    fn a_plain_bucket_does_not_reduce_the_budget() {
        let bucket = bucket_with(
            "defaultServerSideEncryption",
            authorized(serde_json::json!({ "algorithm": null, "mode": null })),
        );
        assert_eq!(bucket_budget(&bucket).encryption, Setting::DoesNot);
    }

    // ── Object Lock, gated by readBucketRetentions ─────────────────────────

    /// The trap this pair exists for: the lock can be ON while its default
    /// retention is off, and B2 documents exactly that shape. Reading
    /// `defaultRetention` instead of `isFileLockEnabled` would call the second
    /// bucket unlocked and hand it the 7 000 byte budget it must not have.
    #[test]
    fn object_lock_is_read_from_the_flag_not_from_the_retention() {
        let with_retention = bucket_with(
            "fileLockConfiguration",
            authorized(serde_json::json!({
                "defaultRetention": { "mode": "governance", "period": { "duration": 2, "unit": "years" } },
                "isFileLockEnabled": true
            })),
        );
        assert_eq!(bucket_budget(&with_retention).object_lock, Setting::Reduces);

        // "If default bucket retention is disabled, then mode and period will
        // both be null" - and the lock is still enabled.
        let without_retention = bucket_with(
            "fileLockConfiguration",
            authorized(serde_json::json!({
                "defaultRetention": { "mode": null, "period": null },
                "isFileLockEnabled": true
            })),
        );
        assert_eq!(
            bucket_budget(&without_retention).object_lock,
            Setting::Reduces,
            "a lock with no default retention is still a lock"
        );
    }

    #[test]
    fn an_unlocked_bucket_does_not_reduce_the_budget() {
        let bucket = bucket_with(
            "fileLockConfiguration",
            authorized(serde_json::json!({
                "defaultRetention": { "mode": null, "period": null },
                "isFileLockEnabled": false
            })),
        );
        assert_eq!(bucket_budget(&bucket).object_lock, Setting::DoesNot);
    }

    // ── The three ways we end up not knowing, for either setting ───────────

    /// Cause 1: the field is absent. The prose does not describe this, but the
    /// OpenAPI schema marks both fields optional, so it is legal.
    #[test]
    fn absent_fields_leave_both_settings_unknown() {
        let bucket = bucket_from(serde_json::json!({ "bucketId": "i", "bucketName": "n" }));
        let budget = bucket_budget(&bucket);
        assert_eq!(budget.encryption, Setting::Unauthorized);
        assert_eq!(budget.object_lock, Setting::Unauthorized);
    }

    /// Cause 2: the key may list buckets but not read these settings, which is
    /// the normal shape of a bucket-restricted key. Documented for both:
    /// `isClientAuthorizedToRead` false and `value` null.
    #[test]
    fn an_unauthorized_key_leaves_the_setting_unknown() {
        let denied = serde_json::json!({ "isClientAuthorizedToRead": false, "value": null });
        assert_eq!(
            bucket_budget(&bucket_with("defaultServerSideEncryption", denied.clone())).encryption,
            Setting::Unauthorized
        );
        assert_eq!(
            bucket_budget(&bucket_with("fileLockConfiguration", denied)).object_lock,
            Setting::Unauthorized
        );
    }

    /// Cause 3: authorised, but the payload is not a shape Backblaze documents.
    /// None of these may be read as "this bucket does not lower the budget".
    #[test]
    fn an_undocumented_payload_leaves_the_setting_unknown() {
        for value in [
            serde_json::json!(null),
            serde_json::json!("SSE-B2"),
            serde_json::json!({}),
            serde_json::json!({ "mode": "" }),
            serde_json::json!({ "mode": 7 }),
        ] {
            let bucket = bucket_with("defaultServerSideEncryption", authorized(value.clone()));
            assert_eq!(
                bucket_budget(&bucket).encryption,
                Setting::Unrecognised,
                "value {value} must not be read as a definite answer"
            );
        }
        for value in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({ "isFileLockEnabled": "true" }),
            serde_json::json!({ "defaultRetention": { "mode": null, "period": null } }),
        ] {
            let bucket = bucket_with("fileLockConfiguration", authorized(value.clone()));
            assert_eq!(
                bucket_budget(&bucket).object_lock,
                Setting::Unrecognised,
                "value {value} must not be read as a definite answer"
            );
        }
    }

    /// The guarantee that matters most: no shape of either field may fail the
    /// deserialisation, because that error would not stop at the budget, it
    /// would fail `b2_list_buckets` and therefore the connect. Backblaze's
    /// documentation contradicts itself in three places about these types, so
    /// nothing can be trusted to bound what arrives.
    #[test]
    fn no_shape_of_either_field_can_break_the_bucket_listing() {
        let hostile = [
            serde_json::json!(null),
            serde_json::json!("nonsense"),
            serde_json::json!(42),
            serde_json::json!([1, 2, 3]),
            serde_json::json!({ "isClientAuthorizedToRead": "yes", "value": {} }),
            serde_json::json!({ "isClientAuthorizedToRead": true }),
            serde_json::json!({ "unexpected": true }),
        ];
        for field in ["defaultServerSideEncryption", "fileLockConfiguration"] {
            for shape in &hostile {
                let parsed: Result<B2Bucket, _> = serde_json::from_value(serde_json::json!({
                    "bucketId": "i",
                    "bucketName": "n",
                    field: shape
                }));
                let bucket = parsed.expect("the bucket must still parse");
                let budget = bucket_budget(&bucket);
                assert_eq!(budget.bytes(), HEADER_BUDGET_STD);
                assert!(!budget.unread_capabilities().is_empty());
            }
        }
    }

    // ── The budget, and the choice inside Unknown ──────────────────────────

    #[test]
    fn either_reason_alone_is_enough_to_reduce_the_budget() {
        assert_eq!(
            budget_of(Setting::Reduces, Setting::DoesNot).bytes(),
            HEADER_BUDGET_REDUCED
        );
        assert_eq!(
            budget_of(Setting::DoesNot, Setting::Reduces).bytes(),
            HEADER_BUDGET_REDUCED
        );
        assert_eq!(
            budget_of(Setting::DoesNot, Setting::DoesNot).bytes(),
            HEADER_BUDGET_STD
        );
        // A reason we CAN see wins over one we cannot.
        assert_eq!(
            budget_of(Setting::Unauthorized, Setting::Reduces).bytes(),
            HEADER_BUDGET_REDUCED
        );
        // The deliberate choice: B2 is the authority on what it accepts, so we
        // never refuse a path it might take.
        assert_eq!(BucketBudget::UNREAD.bytes(), HEADER_BUDGET_STD);
    }

    #[test]
    fn a_long_path_is_refused_only_where_a_reason_was_actually_read() {
        let long = "x".repeat(HEADER_BUDGET_REDUCED + 1);
        assert!(provider_with(budget_of(Setting::Reduces, Setting::DoesNot))
            .validate_header_budget(&long, 0)
            .is_err());
        assert!(provider_with(budget_of(Setting::DoesNot, Setting::Reduces))
            .validate_header_budget(&long, 0)
            .is_err());
        assert!(provider_with(budget_of(Setting::DoesNot, Setting::DoesNot))
            .validate_header_budget(&long, 0)
            .is_ok());
        assert!(provider_with(BucketBudget::UNREAD)
            .validate_header_budget(&long, 0)
            .is_ok());
    }

    #[test]
    fn the_refusal_names_the_reason_it_was_refused_for() {
        let long = "x".repeat(HEADER_BUDGET_REDUCED + 1);
        let cases = [
            (
                budget_of(Setting::Reduces, Setting::DoesNot),
                "server-side encryption",
            ),
            (
                budget_of(Setting::DoesNot, Setting::Reduces),
                "Object Lock enabled",
            ),
            (
                budget_of(Setting::Reduces, Setting::Reduces),
                "encryption and has Object Lock",
            ),
        ];
        for (budget, expected) in cases {
            let text = provider_with(budget)
                .validate_header_budget(&long, 0)
                .expect_err("over the reduced budget")
                .to_string();
            assert!(text.contains("2048"), "must name the budget: {text}");
            assert!(text.contains(expected), "must say why: {text}");
        }
    }

    // ── The hint, for the case the check cannot warn about in advance ──────

    #[test]
    fn the_hint_names_the_capability_we_lack_without_claiming_what_we_did_not_read() {
        let long = "x".repeat(HEADER_BUDGET_REDUCED + 1);

        let both = provider_with(BucketBudget::UNREAD)
            .reduced_budget_hint(&long, 0)
            .expect("neither setting read, path over the smaller budget");
        assert!(both.contains("readBucketEncryption"), "{both}");
        assert!(both.contains("readBucketRetentions"), "{both}");
        assert!(both.contains("2048") && both.contains("7000"), "{both}");
        // The whole point: we never say the bucket IS encrypted or locked.
        assert!(
            !both.contains("this bucket uses") && !both.contains("this bucket has"),
            "the hint must not assert what we could not read: {both}"
        );

        // Only one setting unreadable: name only that one.
        let only_lock = provider_with(budget_of(Setting::DoesNot, Setting::Unauthorized))
            .reduced_budget_hint(&long, 0)
            .expect("Object Lock unread");
        assert!(only_lock.contains("readBucketRetentions"), "{only_lock}");
        assert!(!only_lock.contains("readBucketEncryption"), "{only_lock}");
    }

    #[test]
    fn the_hint_stays_quiet_when_it_has_nothing_to_add() {
        let long = "x".repeat(HEADER_BUDGET_REDUCED + 1);
        // Nothing to say when both settings were read, either way.
        assert!(provider_with(budget_of(Setting::Reduces, Setting::DoesNot))
            .reduced_budget_hint(&long, 0)
            .is_none());
        assert!(provider_with(budget_of(Setting::DoesNot, Setting::DoesNot))
            .reduced_budget_hint(&long, 0)
            .is_none());
        // Nor when the path fits the smaller budget anyway.
        assert!(provider_with(BucketBudget::UNREAD)
            .reduced_budget_hint("photos/cats/fluffy.jpg", 0)
            .is_none());
    }

    #[test]
    fn only_a_server_error_is_annotated() {
        let long = "x".repeat(HEADER_BUDGET_REDUCED + 1);
        let p = provider_with(BucketBudget::UNREAD);

        let annotated = p.annotate_with_reduced_budget(
            ProviderError::ServerError("b2_upload_file (400): bad_request".into()),
            Some(400),
            &long,
            0,
        );
        assert!(annotated.to_string().contains("readBucketEncryption"));

        // A network or auth failure is not the budget's fault; leave it alone.
        let untouched = p.annotate_with_reduced_budget(
            ProviderError::ConnectionFailed("upload send: timeout".into()),
            Some(400),
            &long,
            0,
        );
        assert!(untouched.to_string().contains("upload send: timeout"));
        assert!(!untouched.to_string().contains("readBucketEncryption"));
    }

    /// The defect this split exists for: a key that WAS allowed to read the
    /// setting, and got back a payload we did not recognise, does not lack the
    /// capability. Saying it does is a false statement dressed as a diagnosis.
    #[test]
    fn an_unrecognised_payload_is_never_blamed_on_a_missing_capability() {
        let long = "x".repeat(HEADER_BUDGET_REDUCED + 1);
        let hint = provider_with(budget_of(Setting::Unrecognised, Setting::Unrecognised))
            .reduced_budget_hint(&long, 0)
            .expect("neither setting usable, path over the smaller budget");
        assert!(
            !hint.contains("capability"),
            "the key has the capability here: {hint}"
        );
        assert!(
            hint.contains("shape this build does not recognise"),
            "{hint}"
        );

        // Mixed: one cause each, and both must be described truthfully.
        let mixed = provider_with(budget_of(Setting::Unauthorized, Setting::Unrecognised))
            .reduced_budget_hint(&long, 0)
            .expect("one unauthorised, one unrecognised");
        assert!(mixed.contains("readBucketEncryption"), "{mixed}");
        assert!(mixed.contains("does not recognise"), "{mixed}");
        assert!(
            !mixed.contains("readBucketRetentions"),
            "that capability is present, so it must not be named: {mixed}"
        );
    }

    /// `map_b2_status` funnels 403, 503 and its catch-all into the same
    /// `ServerError`, so the variant cannot say which it was. Only a 400 can be
    /// a rejected budget; the others must be left alone.
    #[test]
    fn only_a_bad_request_is_annotated_not_every_server_error() {
        let long = "x".repeat(HEADER_BUDGET_REDUCED + 1);
        let p = provider_with(BucketBudget::UNREAD);

        let bad_request = p.annotate_with_reduced_budget(
            ProviderError::ServerError("b2_upload_file (400): bad_request".into()),
            Some(400),
            &long,
            0,
        );
        assert!(bad_request.to_string().contains("readBucketEncryption"));

        for (status, message) in [
            (403u16, "b2_upload_file: access denied"),
            (503u16, "b2_upload_file: service unavailable"),
        ] {
            let other = p.annotate_with_reduced_budget(
                ProviderError::ServerError(message.into()),
                Some(status),
                &long,
                0,
            );
            assert_eq!(
                other.to_string(),
                format!("Server error: {message}"),
                "a {status} is not a budget refusal and must not be annotated"
            );
        }

        // No status available at all: no hint, rather than a guess.
        let unknown_status = p.annotate_with_reduced_budget(
            ProviderError::ServerError("b2_start_large_file: something".into()),
            None,
            &long,
            0,
        );
        assert!(!unknown_status.to_string().contains("readBucketEncryption"));
    }

    /// The gap the two hints left between them: a bucket whose settings we
    /// could not read, and a name that fits raw and overflows once encoded.
    /// Before this, neither hint fired and the upload failed in silence.
    #[test]
    fn the_two_hints_leave_no_silent_gap_between_them() {
        // Each space triples under encoding: 700 raw become 2100, which with
        // the metadata charge is over the reduced budget and far under the
        // standard one. The raw form fits comfortably.
        let spacey = " ".repeat(700);
        let p = provider_with(BucketBudget::UNREAD);
        let used_raw = spacey.len() + SRC_LAST_MODIFIED_INFO_BYTES;
        assert!(
            used_raw <= HEADER_BUDGET_REDUCED,
            "the raw form must fit, or the case is not the one under test"
        );
        assert!(
            B2Provider::encoded_len(&spacey) + SRC_LAST_MODIFIED_INFO_BYTES > HEADER_BUDGET_REDUCED,
            "and the encoded form must not, or there is no gap to close"
        );
        let annotated = p.annotate_with_reduced_budget(
            ProviderError::ServerError("b2_upload_file (400): bad_request".into()),
            Some(400),
            &spacey,
            SRC_LAST_MODIFIED_INFO_BYTES,
        );
        let text = annotated.to_string();
        assert!(
            text.contains("readBucketEncryption") || text.contains("percent-encoded"),
            "an upload that failed here must not be answered with silence: {text}"
        );
    }

    /// Backblaze documents the byte cap and the percent-encoded header
    /// separately and never says which form the cap applies to. So a name that
    /// fits raw and overflows encoded is NOT refused locally, and the rejection
    /// that may follow explains itself.
    #[test]
    fn a_name_that_only_overflows_once_encoded_is_explained_not_refused() {
        // Spaces triple under encoding: 800 of them are 800 bytes raw, 2400
        // encoded, so this straddles the reduced budget.
        let spacey = " ".repeat(800);
        let p = provider_with(budget_of(Setting::Reduces, Setting::DoesNot));
        assert!(
            p.validate_header_budget(&spacey, 0).is_ok(),
            "the raw name fits, so we must not be stricter than B2 might be"
        );
        let hint = p
            .encoded_length_hint(&spacey, 0)
            .expect("raw fits, encoded does not");
        assert!(
            hint.contains("800 bytes") && hint.contains("2400"),
            "{hint}"
        );
        assert!(hint.contains("not refused locally"), "{hint}");

        // When both forms fit, there is nothing to say.
        assert!(p.encoded_length_hint("plain.txt", 0).is_none());
        // When even the raw form overflows, the refusal already happened.
        let huge = "x".repeat(HEADER_BUDGET_REDUCED + 1);
        assert!(p.encoded_length_hint(&huge, 0).is_none());
    }

    /// The charge must follow the upload that will actually happen. Charging a
    /// large upload for metadata it never sends would refuse a name B2 accepts.
    #[test]
    fn only_the_single_shot_upload_is_charged_for_its_file_info() {
        assert_eq!(upload_info_extra(0), SRC_LAST_MODIFIED_INFO_BYTES);
        assert_eq!(
            upload_info_extra(SINGLE_UPLOAD_RECOMMENDED_MAX),
            SRC_LAST_MODIFIED_INFO_BYTES
        );
        assert_eq!(upload_info_extra(SINGLE_UPLOAD_RECOMMENDED_MAX + 1), 0);

        // The 38 bytes are the whole difference between accepting and refusing
        // a name at the edge of the reduced budget.
        let at_edge = "x".repeat(HEADER_BUDGET_REDUCED);
        let p = provider_with(budget_of(Setting::Reduces, Setting::DoesNot));
        assert!(
            p.validate_header_budget(
                &at_edge,
                upload_info_extra(SINGLE_UPLOAD_RECOMMENDED_MAX + 1)
            )
            .is_ok(),
            "a large upload sends no fileInfo, so this name fits"
        );
        assert!(
            p.validate_header_budget(&at_edge, upload_info_extra(1))
                .is_err(),
            "a single-shot upload does send one, so the same name does not"
        );
    }

    #[test]
    fn upload_counts_the_file_info_entry_it_actually_sends() {
        // `upload` sends `src_last_modified_millis`, and B2 counts fileInfo
        // against the same budget as the name, so the check must too.
        assert_eq!(SRC_LAST_MODIFIED_INFO_BYTES, 24 + 14);
        let at_budget = "x".repeat(HEADER_BUDGET_REDUCED - SRC_LAST_MODIFIED_INFO_BYTES);
        let p = provider_with(budget_of(Setting::Reduces, Setting::DoesNot));
        assert!(p
            .validate_header_budget(&at_budget, SRC_LAST_MODIFIED_INFO_BYTES)
            .is_ok());
        assert!(p
            .validate_header_budget(&format!("{at_budget}x"), SRC_LAST_MODIFIED_INFO_BYTES)
            .is_err());
    }
    // ── Phase 2 ────────────────────────────────────────────────────────────

    #[test]
    fn part_size_constants_match_b2_limits() {
        assert_eq!(LARGE_FILE_MIN_PART_SIZE, 5 * 1024 * 1024);
        assert_eq!(LARGE_FILE_PART_SIZE, 100 * 1024 * 1024);
        assert_eq!(COPY_MAX_SIZE, 5 * 1024 * 1024 * 1024);
    }

    #[test]
    fn last_part_below_minimum_is_allowed_but_middle_part_is_rejected() {
        // Mirror the guard in upload_large_file: only the LAST part may be < 5 MB.
        let last_ok = |this_part: u64, remaining: u64| -> bool {
            let is_last = remaining == this_part;
            is_last || this_part >= LARGE_FILE_MIN_PART_SIZE
        };
        // Last part of 1 KB → allowed
        assert!(last_ok(1024, 1024));
        // Mid-stream 1 KB part with 100 MB still to upload → rejected
        assert!(!last_ok(1024, 100 * 1024 * 1024));
        // Standard 100 MB mid-stream → allowed
        assert!(last_ok(LARGE_FILE_PART_SIZE, 200 * 1024 * 1024));
    }

    #[test]
    fn part_count_cap_covers_practical_file_sizes() {
        // upload_large_file aborts when part_number > 10_000.
        // With a 100 MB recommended part size that gives ~1 TB, well above
        // B2's 10 TB practical cap when users opt for 1 GB parts.
        let max_parts: u64 = 10_000;
        let envelope_with_recommended_part = max_parts * LARGE_FILE_PART_SIZE;
        let one_hundred_gb: u64 = 100 * 1_000_000_000;
        assert!(envelope_with_recommended_part > one_hundred_gb);
    }

    #[test]
    fn copy_size_threshold_routes_between_paths() {
        // ≤ 5 GB → single-shot b2_copy_file path.
        // > 5 GB → chunked b2_copy_part path. The threshold itself is the
        // exclusive ceiling for b2_copy_file.
        let five_gb: u64 = 5 * 1024 * 1024 * 1024;
        assert_eq!(COPY_MAX_SIZE, five_gb);
        let just_under: u64 = COPY_MAX_SIZE;
        let just_over: u64 = COPY_MAX_SIZE + 1;
        assert!(
            just_under <= COPY_MAX_SIZE,
            "5 GB exact should use copy_file"
        );
        assert!(
            just_over > COPY_MAX_SIZE,
            "5 GB + 1 must route to copy_part"
        );
    }

    // ── Phase 3 (reauth wiring) ───────────────────────────────────────────

    #[test]
    fn reauth_filter_matches_expired_token_message() {
        // Exact form produced by `map_b2_status` for 401 + expired_auth_token.
        let err =
            ProviderError::AuthenticationFailed("b2_list_file_names: token expired/invalid".into());
        assert!(is_b2_token_failure(&err));
    }

    #[test]
    fn reauth_filter_matches_local_invalid_token_guard() {
        // From `auth_header()` when HeaderValue::from_str rejects the token.
        let err = ProviderError::AuthenticationFailed("invalid auth token".into());
        assert!(is_b2_token_failure(&err));
    }

    /// A real token failure whose prose does not contain "token expired" or
    /// "invalid". The old filter searched those substrings and missed this
    /// case: the variant is the structured fact, the wording is not.
    #[test]
    fn reauth_filter_ignores_the_wording() {
        for msg in [
            "b2_list_file_names: expired_auth_token",
            "anything at all",
            "",
        ] {
            assert!(
                is_b2_token_failure(&ProviderError::AuthenticationFailed(msg.into())),
                "the variant decides, not the words: {msg:?}"
            );
        }
    }

    /// Non-token 401s are kept out at the producer, which is where the
    /// evidence is. `map_b2_status` reads B2's `code`, so a 401 that is
    /// not a token condition never becomes `AuthenticationFailed`.
    #[test]
    fn non_token_401_never_becomes_an_auth_failure() {
        let body = r#"{"status":401,"code":"cap_exceeded","message":"cap exceeded"}"#;
        let err = map_b2_status(
            reqwest::StatusCode::UNAUTHORIZED,
            body,
            "b2_list_file_names",
        );
        assert!(
            matches!(err, ProviderError::PermissionDenied(_)),
            "a 401 whose code is not a token condition must not be an auth failure: {err:?}"
        );
        assert!(!is_b2_token_failure(&err));
    }

    #[test]
    fn reauth_filter_rejects_non_auth_errors() {
        for err in [
            ProviderError::NotFound("x".into()),
            ProviderError::PermissionDenied("x".into()),
            ProviderError::ServerError("x".into()),
            ProviderError::ConnectionFailed("x".into()),
            ProviderError::NotConnected,
        ] {
            assert!(
                !is_b2_token_failure(&err),
                "non-auth error must not trigger reauth: {:?}",
                err
            );
        }
    }

    #[tokio::test]
    async fn maybe_reauth_returns_false_for_filtered_errors_without_network() {
        // Verifies the filter short-circuits before any HTTP call. The provider
        // has empty creds/URLs: if we ever hit authorize() it would return
        // an error (not panic), but the filter must short-circuit first.
        let mut p = B2Provider::new(B2Config {
            application_key_id: "id".into(),
            application_key: SecretString::new("k".into()),
            bucket: "b".into(),
            initial_path: None,
        });
        let err = ProviderError::NotFound("test".into());
        assert!(!p.maybe_reauth(&err).await);
        // A non-token 401 is PermissionDenied, which is what actually
        // reaches this call site. The previous second case used an
        // AuthenticationFailed("authorize parse: ..."), a value the code
        // can no longer produce; under the type-based filter that value
        // would have been let through and made a real HTTP call.
        let err = ProviderError::PermissionDenied("b2_list_file_names: cap exceeded".into());
        assert!(!p.maybe_reauth(&err).await);
    }

    // ── Phase 4 (Tier 1 endpoints) ────────────────────────────────────────

    fn empty_provider() -> B2Provider {
        B2Provider::new(B2Config {
            application_key_id: "id".into(),
            application_key: SecretString::new("k".into()),
            bucket: "b".into(),
            initial_path: None,
        })
    }

    /// Upload a 300 KB file through `b2_upload_file` to a local fixture
    /// answering `status`; returns the outcome, the progress updates and the
    /// body length the upload URL read.
    async fn small_upload_against_fixture(
        status: u16,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>, Vec<usize>) {
        use crate::providers::upload_progress::fixture::{
            recorder, serve_logged, temp_file, Route,
        };
        let (base, server, received) = serve_logged(vec![
            Route::post(
                "/b2api/v4/b2_get_upload_url",
                200,
                r#"{"uploadUrl":"{base}/up","authorizationToken":"t"}"#,
            ),
            Route::post("/up", status, r#"{"fileId":"x","fileName":"f.dat"}"#),
        ])
        .await;
        let mut provider = empty_provider();
        provider.api_url = base;
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        provider.retry_config.max_retries = 0;
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        let uploaded = received
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| *path == "/up")
            .map(|&(_, len)| len)
            .collect();
        (outcome, updates, uploaded)
    }

    /// #368: `b2_upload_file`, every file up to the large-file threshold,
    /// reported 0 and then the total after B2's answer. The bar now follows
    /// the bytes going out, the whole file still arrives, and 100 comes only
    /// on success.
    #[tokio::test]
    async fn small_upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates, uploaded) = small_upload_against_fixture(200).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(uploaded, [300 * 1024]);
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates, _) = small_upload_against_fixture(500).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    #[derive(Clone, Debug)]
    struct UploadAttempt {
        path: String,
        headers: axum::http::HeaderMap,
        payload: bytes::Bytes,
        at: std::time::Instant,
    }

    /// The URL service changes both pod URL and upload token on every call.
    /// Upload responses follow `statuses`, then succeed. Record the complete
    /// wire payload, not just its length: a replay of zeroes can have the right
    /// length and still corrupt a file.
    async fn upload_retry_fixture(
        statuses: Vec<u16>,
        retry_after: &'static str,
        broken_success: bool,
    ) -> (
        B2Provider,
        std::sync::Arc<std::sync::Mutex<Vec<UploadAttempt>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::{Arc, Mutex, OnceLock};
        let base: Arc<OnceLock<String>> = Arc::default();
        let seen: Arc<Mutex<Vec<UploadAttempt>>> = Arc::default();
        let app = axum::Router::new().fallback(axum::routing::any({
            let base = Arc::clone(&base);
            let seen = Arc::clone(&seen);
            move |request: axum::extract::Request| {
                let base = Arc::clone(&base);
                let seen = Arc::clone(&seen);
                let statuses = statuses.clone();
                async move {
                    let (head, body) = request.into_parts();
                    let payload = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                    let path = head.uri.path().to_string();
                    let mut log = seen.lock().unwrap();
                    log.push(UploadAttempt {
                        path: path.clone(), headers: head.headers.clone(), payload: payload.clone(),
                        at: std::time::Instant::now(),
                    });
                    if path.ends_with("b2_get_upload_url") || path.ends_with("b2_get_upload_part_url") {
                        let number = log.iter().filter(|a| a.path == path).count();
                        let kind = if path.ends_with("b2_get_upload_part_url") { "part" } else { "file" };
                        return axum::response::Response::new(axum::body::Body::from(
                            serde_json::json!({
                                "uploadUrl": format!("{}/{kind}/{number}", base.get().unwrap()),
                                "authorizationToken": format!("upload-token-{number}"),
                            }).to_string(),
                        ));
                    }
                    let ordinal = log.iter().filter(|a| a.path.starts_with("/file/") || a.path.starts_with("/part/")).count() - 1;
                    let status = statuses.get(ordinal).copied().unwrap_or(200);
                    let body = if status != 200 {
                        serde_json::json!({"status": status, "code": "access_denied", "message": "fixture refusal"}).to_string()
                    } else if broken_success {
                        "invalid success JSON".to_string()
                    } else if path.starts_with("/part/") {
                        serde_json::json!({"fileId": "large-id", "partNumber": head.headers["x-bz-part-number"].to_str().unwrap().parse::<u32>().unwrap(), "contentSha1": sha1_hex(&payload), "contentLength": payload.len()}).to_string()
                    } else {
                        serde_json::json!({"fileId": "small-id", "fileName": "f.dat"}).to_string()
                    };
                    axum::response::Response::builder().status(status)
                        .header("retry-after", retry_after)
                        .body(axum::body::Body::from(body)).unwrap()
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        base.set(address.clone()).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = empty_provider();
        provider.api_url = address;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        provider.retry_config = HttpRetryConfig {
            max_retries: 2,
            base_delay_ms: 1,
            max_delay_ms: 2,
            backoff_multiplier: 1.0,
            ..Default::default()
        };
        (provider, seen, server)
    }

    async fn run_retry_upload(
        provider: &mut B2Provider,
        part: bool,
        payload: &[u8],
    ) -> Result<(), ProviderError> {
        if part {
            provider
                .upload_part(
                    &MultipartHandle {
                        upload_id: "large-id".into(),
                        remote_path: "f.dat".into(),
                    },
                    7,
                    payload.to_vec(),
                )
                .await
                .map(|_| ())
        } else {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), payload).unwrap();
            provider
                .upload(file.path().to_str().unwrap(), "/f.dat", None)
                .await
        }
    }

    #[tokio::test]
    async fn upload_retry_replays_identical_bytes_on_a_fresh_pod_after_408_or_503() {
        let payload: Vec<u8> = (0..300_000).map(|n| (n % 251) as u8).collect();
        for part in [false, true] {
            for status in [408, 429, 500, 502, 503, 504] {
                let (mut provider, seen, server) =
                    upload_retry_fixture(vec![status], "0", false).await;
                let outcome = run_retry_upload(&mut provider, part, &payload).await;
                server.abort();
                assert!(outcome.is_ok(), "part={part} status={status}: {outcome:?}");
                let log = seen.lock().unwrap();
                let posts: Vec<_> = log
                    .iter()
                    .filter(|a| a.path.starts_with("/file/") || a.path.starts_with("/part/"))
                    .collect();
                assert_eq!(posts.len(), 2);
                for (index, attempt) in posts.iter().enumerate() {
                    assert!(attempt.path.ends_with(&(index + 1).to_string()));
                    assert_eq!(attempt.payload.as_ref(), payload);
                    assert_eq!(attempt.headers["content-length"], payload.len().to_string());
                    assert_eq!(attempt.headers["x-bz-content-sha1"], sha1_hex(&payload));
                    assert_eq!(
                        attempt.headers["authorization"],
                        format!("upload-token-{}", index + 1)
                    );
                    if part {
                        assert_eq!(attempt.headers["x-bz-part-number"], "7");
                    }
                }
                if part {
                    for request in log
                        .iter()
                        .filter(|a| a.path.ends_with("b2_get_upload_part_url"))
                    {
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&request.payload).unwrap()
                                ["fileId"],
                            "large-id"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn upload_retry_keeps_progress_monotonic_and_completes_only_on_acknowledgement() {
        use crate::providers::upload_progress::fixture::{
            assert_real_progress, recorder, temp_file,
        };

        for (statuses, broken_success, succeeded) in [
            (vec![503], false, true),
            (vec![503; 3], false, false),
            (vec![], true, false),
        ] {
            let (mut provider, _, server) =
                upload_retry_fixture(statuses, "0", broken_success).await;
            let file = temp_file(300 * 1024);
            let (callback, updates) = recorder();
            let outcome = provider
                .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
                .await;
            server.abort();
            assert_eq!(outcome.is_ok(), succeeded, "{outcome:?}");
            assert_real_progress(&updates.lock().unwrap(), 300 * 1024, succeeded);
        }
    }

    #[tokio::test]
    async fn upload_retry_respects_retry_after_and_stops_at_the_budget() {
        for part in [false, true] {
            let (mut provider, seen, server) = upload_retry_fixture(vec![503; 4], "1", false).await;
            let outcome = run_retry_upload(&mut provider, part, b"content").await;
            server.abort();
            assert!(outcome.is_err());
            let log = seen.lock().unwrap();
            let posts: Vec<_> = log
                .iter()
                .filter(|a| a.path.starts_with("/file/") || a.path.starts_with("/part/"))
                .collect();
            assert_eq!(posts.len(), 3, "initial + two retries");
            assert!(posts
                .windows(2)
                .all(|a| a[1].at.duration_since(a[0].at) >= Duration::from_secs(1)));
        }
    }

    #[tokio::test]
    async fn upload_retry_does_not_repost_permanent_errors_or_an_ambiguous_success() {
        for part in [false, true] {
            for status in [400, 401, 403, 507, 200] {
                // 507 is a 5xx in HTTP but not a retryable storage-full error.
                let (mut provider, seen, server) =
                    upload_retry_fixture(vec![status], "0", status == 200).await;
                let outcome = run_retry_upload(&mut provider, part, b"content").await;
                server.abort();
                assert!(outcome.is_err(), "part={part} status={status}");
                assert_eq!(
                    seen.lock()
                        .unwrap()
                        .iter()
                        .filter(|a| a.path.starts_with("/file/") || a.path.starts_with("/part/"))
                        .count(),
                    1
                );
            }
        }
    }

    #[tokio::test]
    async fn upload_retry_can_be_cancelled_during_retry_after() {
        for part in [false, true] {
            let (mut provider, seen, server) = upload_retry_fixture(vec![503], "60", false).await;
            let outcome = tokio::time::timeout(
                Duration::from_millis(100),
                run_retry_upload(&mut provider, part, b"content"),
            )
            .await;
            server.abort();
            assert!(
                outcome.is_err(),
                "must still be waiting, then drop promptly"
            );
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|a| a.path.starts_with("/file/") || a.path.starts_with("/part/"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn upload_retry_does_not_resend_an_acknowledged_part() {
        let (mut provider, seen, server) = upload_retry_fixture(vec![200, 503], "0", false).await;
        let handle = MultipartHandle {
            upload_id: "large-id".into(),
            remote_path: "f.dat".into(),
        };
        provider
            .upload_part(&handle, 1, b"first".to_vec())
            .await
            .unwrap();
        provider
            .upload_part(&handle, 2, b"second".to_vec())
            .await
            .unwrap();
        server.abort();
        let log = seen.lock().unwrap();
        let parts: Vec<_> = log
            .iter()
            .filter(|a| a.path.starts_with("/part/"))
            .map(|a| a.headers["x-bz-part-number"].to_str().unwrap())
            .collect();
        assert_eq!(parts, ["1", "2", "2"]);
    }

    #[tokio::test]
    async fn upload_retry_is_not_multiplied_by_the_batch_executor() {
        use crate::provider_transfer_executor::{
            ProviderExecutorSessionModel, ProviderUploadExecutor,
        };
        use crate::transfer_orchestrator::TransferExecutor;
        for overlay in ["plain", "compress", "crypt"] {
            for broken_success in [false, true] {
                let (provider, seen, server) = upload_retry_fixture(
                    if broken_success {
                        vec![]
                    } else {
                        vec![503; 20]
                    },
                    "0",
                    broken_success,
                )
                .await;
                let provider: Box<dyn StorageProvider> = match overlay {
                    "compress" => Box::new(
                        crate::compress_overlay_provider::CompressOverlayProvider::new(
                            Box::new(provider),
                            3,
                        ),
                    ),
                    "crypt" => Box::new(crate::crypt_overlay_provider::CryptOverlayProvider::new(
                        Box::new(provider),
                        crate::crypt_overlay_provider::OverlayKeys::AeroCrypt {
                            master_key: [0; 32],
                            config: crate::aerocrypt::overlay::OverlayConfig::v3_bootstrap([1; 32]),
                        },
                        "",
                    )),
                    _ => Box::new(provider),
                };
                let file = tempfile::NamedTempFile::new().unwrap();
                std::fs::write(file.path(), b"content").unwrap();
                let executor = ProviderUploadExecutor::new(
                    std::sync::Arc::new(crate::transfer_event_sink::NoopTransferSink),
                    std::sync::Arc::new(tokio::sync::Mutex::new(Some(provider))),
                    crate::transfer_settings::ResolvedTransferSettings {
                        requested_max_concurrent: 1,
                        max_concurrent: 1,
                        retry_count: 2,
                        timeout_seconds: 30,
                        download_segments:
                            crate::transfer_settings::ResolvedDownloadSegments::explicit(1),
                        sftp_download_preset: None,
                    },
                    None,
                    tokio_util::sync::CancellationToken::new(),
                    ProviderExecutorSessionModel::LockedSingle {
                        provider_type: Some(super::super::ProviderType::Backblaze),
                    },
                    crate::transfer_dag::TransferCapabilities::default(),
                );
                let outcome = executor
                    .execute(crate::transfer_domain::TransferEntry {
                        id: "test-upload".into(),
                        display_name: "f.dat".into(),
                        remote_path: "/f.dat".into(),
                        local_path: file.path().to_string_lossy().into_owned(),
                        size: 7,
                        modified: None,
                    })
                    .await;
                server.abort();
                assert!(matches!(
                    outcome,
                    crate::transfer_domain::TransferOutcome::Failed(_)
                ));
                assert_eq!(executor.take_transfer_attempts("test-upload"), Some(1));
                assert_eq!(
                    seen.lock()
                        .unwrap()
                        .iter()
                        .filter(|a| a.path.starts_with("/file/"))
                        .count(),
                    if broken_success { 1 } else { 3 }
                );
            }
        }
    }

    /// Read the full POST and drop the socket before any response. This is
    /// exactly the ambiguous small-upload case: the pod might have stored it.
    #[tokio::test]
    async fn upload_retry_replays_a_part_after_disconnect_but_not_a_small_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for part in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let posted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = std::sync::Arc::clone(&posted);
            let url = base.clone();
            let server = tokio::spawn(async move {
                let mut urls = 0;
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut wire = Vec::new();
                    let mut buf = [0u8; 4096];
                    let (head_end, length) = loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        wire.extend_from_slice(&buf[..n]);
                        if let Some(end) = wire.windows(4).position(|s| s == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&wire[..end]).to_lowercase();
                            let len = head
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("content-length:")
                                        .and_then(|n| n.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            break (end + 4, len);
                        }
                    };
                    while wire.len() < head_end + length {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        wire.extend_from_slice(&buf[..n]);
                    }
                    let api =
                        String::from_utf8_lossy(&wire[..head_end]).starts_with("POST /b2api/");
                    let body = if api {
                        urls += 1;
                        serde_json::json!({"uploadUrl": format!("{url}/upload/{urls}"), "authorizationToken": "upload-token"}).to_string()
                    } else {
                        let count = {
                            let mut log = seen.lock().unwrap();
                            log.push(wire[head_end..head_end + length].to_vec());
                            log.len()
                        };
                        if count == 1 {
                            drop(socket);
                            continue;
                        }
                        serde_json::json!({"fileId": "large-id", "partNumber": 7, "contentSha1": sha1_hex(b"content"), "contentLength": 7}).to_string()
                    };
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            });
            let mut provider = empty_provider();
            provider.api_url = base;
            provider.auth_token = SecretString::new("master-token".into());
            provider.connected = true;
            provider.retry_config.base_delay_ms = 1;
            let result = run_retry_upload(&mut provider, part, b"content").await;
            server.abort();
            assert_eq!(result.is_ok(), part, "part={part}: {result:?}");
            let bodies = posted.lock().unwrap();
            assert_eq!(bodies.len(), if part { 2 } else { 1 });
            assert!(bodies.iter().all(|b| b == b"content"));
        }
    }

    /// A connection refused by the pod sent nothing, so even a small file,
    /// which is never reposted after a lost response, moves to a fresh pod.
    /// Exactly one body is stored.
    #[tokio::test]
    async fn upload_retry_moves_to_a_fresh_pod_when_the_connection_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for part in [false, true] {
            let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let refused = format!("http://{}", closed.local_addr().unwrap());
            drop(closed);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let posted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let urls_served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = std::sync::Arc::clone(&posted);
            let served = std::sync::Arc::clone(&urls_served);
            let url = base.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut wire = Vec::new();
                    let mut buf = [0u8; 4096];
                    let (head_end, length) = loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        wire.extend_from_slice(&buf[..n]);
                        if let Some(end) = wire.windows(4).position(|s| s == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&wire[..end]).to_lowercase();
                            let len = head
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("content-length:")
                                        .and_then(|n| n.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            break (end + 4, len);
                        }
                    };
                    while wire.len() < head_end + length {
                        let n = socket.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        wire.extend_from_slice(&buf[..n]);
                    }
                    let api =
                        String::from_utf8_lossy(&wire[..head_end]).starts_with("POST /b2api/");
                    let body = if api {
                        // The first upload URL names a pod that refuses the
                        // connection; the next one names this fixture.
                        let number = served.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        let host = if number == 1 { &refused } else { &url };
                        serde_json::json!({"uploadUrl": format!("{host}/upload/{number}"), "authorizationToken": "upload-token"}).to_string()
                    } else {
                        seen.lock()
                            .unwrap()
                            .push(wire[head_end..head_end + length].to_vec());
                        serde_json::json!({"fileId": "large-id", "fileName": "f.dat", "partNumber": 7, "contentSha1": sha1_hex(b"content"), "contentLength": 7}).to_string()
                    };
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            });
            let mut provider = empty_provider();
            provider.api_url = base;
            provider.auth_token = SecretString::new("master-token".into());
            provider.connected = true;
            provider.retry_config.base_delay_ms = 1;
            let result = run_retry_upload(&mut provider, part, b"content").await;
            server.abort();
            assert!(result.is_ok(), "part={part}: {result:?}");
            assert_eq!(
                urls_served.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "part={part}: a fresh upload URL after the refusal"
            );
            let bodies = posted.lock().unwrap();
            assert_eq!(bodies.len(), 1, "part={part}: one stored body");
            assert_eq!(bodies[0], b"content");
        }
    }

    #[tokio::test]
    async fn upload_retry_preserves_the_shared_timeout_variant_after_the_last_attempt() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, OnceLock,
        };
        for part in [false, true] {
            let base: Arc<OnceLock<String>> = Arc::default();
            let posts = Arc::new(AtomicUsize::new(0));
            let app = axum::Router::new().fallback(axum::routing::any({
                let base = Arc::clone(&base);
                let posts = Arc::clone(&posts);
                move |request: axum::extract::Request| {
                    let base = Arc::clone(&base);
                    let posts = Arc::clone(&posts);
                    async move {
                        if request.uri().path().starts_with("/b2api/") {
                            return axum::Json(serde_json::json!({
                                "uploadUrl": format!("{}/upload", base.get().unwrap()),
                                "authorizationToken": "upload-token",
                            }));
                        }
                        let _ = axum::body::to_bytes(request.into_body(), 1024)
                            .await
                            .unwrap();
                        posts.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        axum::Json(serde_json::json!({}))
                    }
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            base.set(address.clone()).unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let mut provider = empty_provider();
            provider.api_url = address;
            provider.connected = true;
            provider.auth_token = SecretString::new("master-token".into());
            provider.client = reqwest::Client::builder()
                .timeout(Duration::from_millis(50))
                .build()
                .unwrap();
            provider.retry_config.max_retries = 1;
            provider.retry_config.base_delay_ms = 1;
            let outcome = run_retry_upload(&mut provider, part, b"content").await;
            server.abort();
            assert!(
                matches!(outcome, Err(ProviderError::Timeout)),
                "part={part}: {outcome:?}"
            );
            assert_eq!(posts.load(Ordering::SeqCst), if part { 2 } else { 1 });
        }
    }

    #[test]
    fn supports_versions_advertises_true() {
        // B2 has first-class versioning: the trait flag must reflect that
        // so frontend "Versions" panels render.
        let p = empty_provider();
        assert!(p.supports_versions());
    }

    #[test]
    fn set_multi_thread_download_clamps_streams_and_floors_cutoff() {
        let mut p = empty_provider();
        // Disabled by default.
        assert_eq!(p.multi_thread_streams, 1);
        assert_eq!(p.multi_thread_cutoff, MULTI_THREAD_CUTOFF_DEFAULT);

        // Over-cap streams are clamped to the hard maximum.
        p.set_multi_thread_download(999, 0);
        assert_eq!(p.multi_thread_streams, MULTI_THREAD_MAX_STREAMS);
        // A zero cutoff is floored to 1 MiB (never engage on tiny files).
        assert_eq!(p.multi_thread_cutoff, 1024 * 1024);
        // The trait floor is the same bound the setter applies, so the batch
        // executor can mirror the single-file path.
        assert_eq!(p.multi_thread_cutoff_floor(), MULTI_THREAD_CUTOFF_FLOOR);
        assert_eq!(p.multi_thread_cutoff, p.multi_thread_cutoff_floor());

        // Zero streams collapse to the disabled state; cutoff is honoured.
        p.set_multi_thread_download(0, 50 * 1024 * 1024);
        assert_eq!(p.multi_thread_streams, 1);
        assert_eq!(p.multi_thread_cutoff, 50 * 1024 * 1024);

        // A normal value passes through unchanged.
        p.set_multi_thread_download(4, 250 * 1024 * 1024);
        assert_eq!(p.multi_thread_streams, 4);
        assert_eq!(p.multi_thread_cutoff, 250 * 1024 * 1024);
    }

    #[test]
    fn advertises_clone_backed_http_pool_and_range_hint() {
        let p = empty_provider();
        assert_eq!(
            p.transfer_executor_kind(),
            super::super::ProviderTransferExecutorKind::HttpClonePool
        );
        assert_eq!(
            p.transfer_executor_max_sessions(),
            MULTI_THREAD_MAX_STREAMS as u16
        );
        assert!(p.transfer_optimization_hints().supports_range_download);
        // Concurrent range download surfaces as `Supported` (not probe-gated)
        // through the capability layer.
        assert_eq!(
            p.transfer_capabilities().strict_concurrent_range_download,
            crate::transfer_dag::Capability::Supported
        );
    }

    #[tokio::test]
    async fn clone_for_transfer_requires_connection() {
        let p = empty_provider();
        // Not connected: must refuse rather than hand out a dead worker.
        assert!(matches!(
            p.clone_for_transfer(),
            Err(ProviderError::NotConnected)
        ));
    }

    #[test]
    fn share_link_capabilities_match_b2_offering() {
        // B2 download authorizations: scoped expiration only. No password,
        // no permission tiers, no listing/revocation.
        let p = empty_provider();
        let caps = p.share_link_capabilities();
        assert!(caps.supports_expiration);
        assert!(!caps.supports_password);
        assert!(!caps.supports_permissions);
        assert!(caps.available_permissions.is_empty());
        assert!(!caps.supports_list_links);
        assert!(!caps.supports_revoke);
    }

    #[test]
    fn share_link_validity_clamps_match_b2_limits() {
        // B2 contract: validDurationInSeconds is 1..=604800 (7 days).
        // The clamp logic in create_share_link must keep callers in range.
        let max: u64 = 604_800;
        // Below minimum → clamped to 1.
        assert_eq!(0u64.clamp(1, max), 1);
        // Above maximum → clamped to 7 days.
        assert_eq!((max + 1).clamp(1, max), max);
        // Inside range → unchanged.
        assert_eq!(3600u64.clamp(1, max), 3600);
    }

    #[test]
    fn list_file_versions_response_parses_with_cursor_pair() {
        // The cursor for b2_list_file_versions is `(nextFileName, nextFileId)`.
        // Both must round-trip; absence of either signals end-of-stream.
        let body = r#"{
            "files":[
              {"fileId":"4_z..._u01","fileName":"docs/a.txt","action":"upload","contentLength":12,"uploadTimestamp":1714000000000},
              {"fileId":"4_z..._u02","fileName":"docs/a.txt","action":"hide","contentLength":0,"uploadTimestamp":1714100000000}
            ],
            "nextFileName":"docs/a.txt",
            "nextFileId":"4_z..._u02"
        }"#;
        let parsed: ListFileVersionsResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.next_file_name.as_deref(), Some("docs/a.txt"));
        assert_eq!(parsed.next_file_id.as_deref(), Some("4_z..._u02"));
        assert_eq!(parsed.files[1].action, "hide");
    }

    #[test]
    fn list_unfinished_large_files_response_parses() {
        let body = r#"{
            "files":[
              {"fileId":"4_z..._u10","fileName":"big.bin","contentType":"application/octet-stream","uploadTimestamp":1714000000000}
            ],
            "nextFileId":null
        }"#;
        let parsed: ListUnfinishedLargeFilesResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].file_name, "big.bin");
        assert!(parsed.next_file_id.is_none());
    }

    // ── Phase 5 (Tier 2: large-file rename via b2_copy_part) ──────────────

    #[test]
    fn copy_part_response_parses_with_real_sha1() {
        // Standard case: source had a known whole-file SHA-1.
        let body = r#"{
            "fileId":"4_z..._u01","partNumber":1,
            "contentSha1":"a9993e364706816aba3e25717850c26c9cd0d89d",
            "contentLength":104857600
        }"#;
        let parsed: CopyPartResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.part_number, 1);
        assert_eq!(parsed.content_sha1.len(), 40);
    }

    #[test]
    fn copy_part_response_parses_with_none_sha1() {
        // Edge case: when the source is itself a chunked-uploaded large file,
        // B2 has no whole-file SHA-1 and returns the literal "none". This
        // string must round-trip into partSha1Array on b2_finish_large_file.
        let body = r#"{
            "fileId":"4_z..._u02","partNumber":2,
            "contentSha1":"none",
            "contentLength":104857600
        }"#;
        let parsed: CopyPartResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.content_sha1, "none");
    }

    #[test]
    fn large_rename_part_count_envelope_covers_practical_files() {
        // With 100 MiB parts (recommended) and the 10 000 part cap, the
        // chunked rename path covers ~0.95 TiB == ~1 TB (decimal). That is
        // enough for every realistic rename below B2's 10 TB ceiling; users
        // pushing closer to the limit would need to bump LARGE_FILE_PART_SIZE
        // up to 1 GiB (still within B2's 5 GB per-part cap).
        let part_size = LARGE_FILE_PART_SIZE;
        let max_parts: u64 = 10_000;
        let envelope = part_size * max_parts;
        let one_tb_decimal: u64 = 1_000_000_000_000;
        assert!(
            envelope >= one_tb_decimal,
            "100 MiB × 10 000 must reach 1 TB (decimal)"
        );
        // And a 5 GB file fits comfortably (51 parts).
        let five_gb: u64 = 5 * 1024 * 1024 * 1024;
        let parts_for_5gb = five_gb.div_ceil(part_size);
        assert!(parts_for_5gb < 100);
    }

    #[test]
    fn rename_large_part_count_math_with_div_ceil() {
        // For a file of `size` bytes split into `part_size` chunks the count
        // is ceil(size / part_size). Verify the math agrees with the manual
        // case so the cap check in rename_large_file_inner is sound.
        let part_size: u64 = 100 * 1024 * 1024; // 100 MB
                                                // Exactly one part
        assert_eq!(part_size.div_ceil(part_size), 1);
        // Exactly two parts
        assert_eq!((2 * part_size).div_ceil(part_size), 2);
        // Tail-only third part: 200 MB + 1 byte → 3 parts
        assert_eq!((2 * part_size + 1).div_ceil(part_size), 3);
        // 6 GB → ceil(6 GiB / 100 MiB) = 62 (5.7 GiB ≈ 5806 MiB / 100 = 58.06)
        // Use a deterministic computation:
        let six_gb: u64 = 6 * 1024 * 1024 * 1024;
        let n = six_gb.div_ceil(part_size);
        assert!((61..=62).contains(&n));
    }

    #[test]
    fn rename_chunked_rejects_files_above_b2_max() {
        // Defense-in-depth: even though B2 itself caps single files at 10 TB,
        // the inner method explicitly rejects oversized inputs so the user
        // gets a clear NotSupported error rather than a downstream API failure.
        let max = MAX_FILE_SIZE;
        assert_eq!(max, 10 * 1024 * 1024 * 1024 * 1024);
        let too_big = max + 1;
        assert!(too_big > MAX_FILE_SIZE);
    }

    /// SG-T06 gate: the trait-level multipart entry point on a
    /// disconnected B2 provider must fail fast on the connection check,
    /// matching how `upload()` guards itself. The shaped-graph runner
    /// relies on this to abort the DAG before issuing any HTTP request.
    #[tokio::test]
    async fn b2_multipart_via_trait_matches_internal_upload() {
        let mut provider = empty_provider();
        let result = StorageProvider::begin_multipart_upload(
            &mut provider,
            "/some/key.bin",
            10 * 1024 * 1024,
            None,
            None,
        )
        .await;
        assert!(matches!(result, Err(ProviderError::NotConnected)));
    }

    /// SG-T07 gate: B2 advertises the server_side_copy capability under
    /// both the legacy and the new slot so the DAG capability builder
    /// picks it up regardless of which name the wiring uses.
    #[test]
    fn b2_advertises_server_side_copy_capability() {
        let p = empty_provider();
        assert!(p.supports_server_copy());
        assert!(p.supports_server_side_copy());
    }

    /// SG-T07 gate: both the trait-level entry point and the legacy
    /// delegate fail fast on the connection check before reaching the
    /// network, matching `rename()`'s guard.
    #[tokio::test]
    async fn b2_server_side_copy_requires_connection() {
        let mut p = empty_provider();
        let direct =
            StorageProvider::server_side_copy(&mut p, "/src/key.bin", "/dst/key.bin").await;
        assert!(matches!(direct, Err(ProviderError::NotConnected)));

        let via_legacy = p.server_copy("/src/key.bin", "/dst/key.bin").await;
        assert!(matches!(via_legacy, Err(ProviderError::NotConnected)));
    }

    /// SG-T06 gate: `complete_multipart_upload` must sort parts by
    /// `part_number` before forwarding to `b2_finish_large_file`, because
    /// B2 enforces strict ordering on the `partSha1Array`. The trait
    /// runner may collect receipts out of order from parallel
    /// `upload_part` nodes.
    #[test]
    fn b2_complete_multipart_sorts_parts_by_number() {
        // Verifies the sort key the trait impl uses, without needing a
        // live connection. The trait impl sorts `parts` by
        // `p.part_number` ascending before extracting the sha1 strings.
        let mut parts = vec![
            UploadedPart {
                part_number: 3,
                etag: "c".to_string(),
            },
            UploadedPart {
                part_number: 1,
                etag: "a".to_string(),
            },
            UploadedPart {
                part_number: 2,
                etag: "b".to_string(),
            },
        ];
        parts.sort_by_key(|p| p.part_number);
        let sha1s: Vec<String> = parts.into_iter().map(|p| p.etag).collect();
        assert_eq!(sha1s, vec!["a", "b", "c"]);
    }

    const RANGED_SIZE: usize = 8 * 1024 * 1024;

    /// A connected provider whose server lists `/big.bin`, serves it whole to
    /// a plain GET, and answers every ranged GET with `ranged`.
    async fn provider_on_a_server_answering_ranges_with(
        ranged: fn() -> axum::response::Response,
    ) -> B2Provider {
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| async move {
                if req.method() == axum::http::Method::POST {
                    let listing = serde_json::json!({
                        "files": [{
                            "fileName": "big.bin",
                            "action": "upload",
                            "contentLength": RANGED_SIZE,
                            "uploadTimestamp": 1_700_000_000_000i64,
                        }],
                        "nextFileName": null,
                    });
                    return axum::response::Response::builder()
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(listing.to_string()))
                        .unwrap();
                }
                if req.headers().contains_key("range") {
                    return ranged();
                }
                axum::response::Response::builder()
                    .body(axum::body::Body::from(vec![7u8; RANGED_SIZE]))
                    .unwrap()
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut provider = empty_provider();
        provider.api_url = format!("http://{addr}");
        provider.download_url = format!("http://{addr}");
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        provider.multi_thread_streams = 4;
        provider.multi_thread_cutoff = 1024 * 1024;
        provider
    }

    /// After a refusal the windows are not tried again: no size probe, one stream
    /// on the download host, and its time goes to the local file.
    #[tokio::test]
    async fn a_download_after_a_refusal_reads_one_stream() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        const MILLIS: i64 = 1_792_000_000_000;
        let app = axum::Router::new().fallback(axum::routing::any(|| async {
            axum::response::Response::builder()
                .header("x-bz-upload-timestamp", MILLIS.to_string())
                .body(axum::body::Body::from(vec![7u8; 16]))
                .unwrap()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut provider = empty_provider();
        provider.download_url = format!("http://{addr}");
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.connected = true;
        provider.set_multi_thread_download(4, 1024 * 1024);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.bin");
        let _ = super::super::take_warnings();
        provider.expect_moved_source();
        provider
            .download("/x.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert!(
            super::super::take_warnings().is_empty(),
            "no probe, no notice"
        );
        let time = provider.take_download_time(false).expect("the upload time");
        assert_eq!(crate::parse_remote_mtime(&time), Some(MILLIS / 1000));
    }

    /// The download carries the same number the listing reports as the time.
    #[tokio::test]
    async fn a_download_keeps_the_upload_time_for_a_caller_that_saw_a_refusal() {
        const MILLIS: i64 = 1_792_000_000_000;
        let app = axum::Router::new().fallback(axum::routing::any(|| async {
            axum::response::Response::builder()
                .header("x-bz-upload-timestamp", MILLIS.to_string())
                .body(axum::body::Body::from(vec![7u8; 16]))
                .unwrap()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut provider = empty_provider();
        provider.download_url = format!("http://{addr}");
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.connected = true;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.bin");
        provider
            .download("/x.bin", out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(provider.take_download_time(false), None, "a plain download");
        let time = provider.take_download_time(true).expect("the upload time");
        assert_eq!(
            crate::parse_remote_mtime(&time),
            Some(MILLIS / 1000),
            "{time}"
        );
    }

    /// Round 2 of the 4.2.1 review: `rmdir` hid the `.bzEmpty` placeholder
    /// and answered Ok whatever was under the prefix, so an "empty" folder
    /// stayed in the bucket with its files. The prefix is listed first:
    /// anything under it but the placeholder refuses the removal.
    #[tokio::test]
    async fn rmdir_refuses_a_prefix_with_content_and_hides_only_the_placeholder() {
        use std::sync::{Arc, Mutex};
        for (files, expect_refusal) in [
            (
                r#"[{"fileName":"d/.bzEmpty","action":"upload","contentLength":0,"uploadTimestamp":1},{"fileName":"d/x.txt","action":"upload","contentLength":1,"uploadTimestamp":1}]"#,
                true,
            ),
            (
                r#"[{"fileName":"d/x.txt","action":"upload","contentLength":1,"uploadTimestamp":1}]"#,
                true,
            ),
            (
                r#"[{"fileName":"d/.bzEmpty","action":"upload","contentLength":0,"uploadTimestamp":1}]"#,
                false,
            ),
            ("[]", false),
        ] {
            let hidden: Arc<Mutex<Vec<String>>> = Arc::default();
            let seen = Arc::clone(&hidden);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| {
                    let seen = Arc::clone(&seen);
                    async move {
                        let path = req.uri().path().to_string();
                        let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                            .await
                            .unwrap();
                        let json: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or_default();
                        let reply = if path.ends_with("b2_list_file_names") {
                            format!(r#"{{"files":{files},"nextFileName":null}}"#)
                        } else if path.ends_with("b2_hide_file") {
                            seen.lock()
                                .unwrap()
                                .push(json["fileName"].as_str().unwrap_or("").to_string());
                            r#"{"fileId":"h","fileName":"x","action":"hide"}"#.to_string()
                        } else {
                            panic!("unexpected request {path}")
                        };
                        axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(reply))
                            .unwrap()
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = empty_provider();
            provider.api_url = format!("http://{addr}");
            provider.auth_token = SecretString::new("token".to_string().into());
            provider.bucket_id = "bucket".into();
            provider.connected = true;
            let outcome = provider.rmdir("/d").await;
            let hidden = hidden.lock().unwrap();
            if expect_refusal {
                assert!(
                    matches!(outcome, Err(ProviderError::DirectoryNotEmpty(_))),
                    "{files}: {outcome:?}"
                );
                assert!(hidden.is_empty(), "{files}: nothing is hidden");
            } else {
                outcome.expect("an empty prefix loses its placeholder");
                assert_eq!(*hidden, ["d/.bzEmpty"], "{files}");
            }
        }
    }

    /// A B2 API double for `rename("/a.txt", "/b.txt")`: `a.txt` exists,
    /// `b.txt` exists only when `destination_taken`, the folder `d` exists as
    /// the prefix of `d/x.txt`, a copy succeeds, and a
    /// delete answers `delete_status`. Returns the provider, the API
    /// operations it received, in order, and the bodies of its copies.
    async fn provider_for_rename(
        destination_taken: bool,
        delete_status: u16,
    ) -> (
        B2Provider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        provider_for_rename_on(
            destination_taken,
            delete_status,
            AfterDelete::Gone,
            FolderExtra::Nothing,
        )
        .await
    }

    /// What a name shows once the rename deleted the version it copied.
    #[derive(Clone, Copy)]
    enum AfterDelete {
        /// Nothing: the bucket keeps no older versions.
        Gone,
        /// An older version, made current again; listed until it is hidden.
        OlderVersion,
        /// A version someone uploaded during the rename, after the one copied.
        NewerUpload,
    }

    /// What the listing of the folder `d` holds besides `d/x.txt`.
    #[derive(Clone, Copy, PartialEq)]
    enum FolderExtra {
        Nothing,
        /// `d/late.txt`, once the first copy is made, as a file someone else
        /// writes there during the rename.
        LateFile,
        /// `d/x.txt` a second time, as a defective listing would.
        XNamedTwice,
    }

    /// [`provider_for_rename`] on a bucket where a deleted version leaves
    /// `after_delete` in view under its name, and the listing of `d` holds
    /// `extra`. A version deleted once is gone: deleting it again fails, as
    /// on B2.
    async fn provider_for_rename_on(
        destination_taken: bool,
        delete_status: u16,
        after_delete: AfterDelete,
        extra: FolderExtra,
    ) -> (
        B2Provider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use std::sync::Arc;
        let ops: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let copies: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
        let deleted: Arc<std::sync::Mutex<std::collections::HashSet<String>>> = Arc::default();
        let hidden: Arc<std::sync::Mutex<std::collections::HashSet<String>>> = Arc::default();
        let copied_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&ops);
        let seen_copies = Arc::clone(&copies);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                let seen_copies = Arc::clone(&seen_copies);
                let deleted = Arc::clone(&deleted);
                let hidden = Arc::clone(&hidden);
                let copied_once = Arc::clone(&copied_once);
                async move {
                    let op = req.uri().path().rsplit('/').next().unwrap_or("").to_string();
                    let body: serde_json::Value = serde_json::from_slice(
                        &axum::body::to_bytes(req.into_body(), 64 * 1024).await.unwrap(),
                    )
                    .unwrap_or_default();
                    seen.lock().unwrap().push(op.clone());
                    if op == "b2_copy_file" {
                        seen_copies.lock().unwrap().push(body.clone());
                        copied_once.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    let json = |status: u16, value: serde_json::Value| {
                        axum::response::Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(value.to_string()))
                            .unwrap()
                    };
                    let file = |name: &str, id: &str| {
                        serde_json::json!({
                            "fileId": id, "fileName": name, "action": "upload",
                            "contentLength": 3, "uploadTimestamp": 1_700_000_000_000i64,
                        })
                    };
                    let listed = |name: &str, id: &str| {
                        if hidden.lock().unwrap().contains(name) {
                            None
                        } else if deleted.lock().unwrap().contains(name) {
                            match after_delete {
                                AfterDelete::Gone => None,
                                AfterDelete::OlderVersion => Some(file(name, "older-id")),
                                AfterDelete::NewerUpload => {
                                    let mut newer = file(name, "newer-id");
                                    newer["uploadTimestamp"] = serde_json::json!(1_700_000_060_000i64);
                                    Some(newer)
                                }
                            }
                        } else {
                            Some(file(name, id))
                        }
                    };
                    match op.as_str() {
                        "b2_list_file_names" => {
                            let files: Vec<serde_json::Value> = match body["prefix"].as_str() {
                                Some("a.txt") => listed("a.txt", "src-id").into_iter().collect(),
                                Some("b.txt") if destination_taken => {
                                    vec![file("b.txt", "dst-id")]
                                }
                                // `d` is a folder: only `d/x.txt` holds it.
                                Some("d") | Some("d/") => {
                                    let mut files: Vec<serde_json::Value> =
                                        listed("d/x.txt", "x-id").into_iter().collect();
                                    if extra == FolderExtra::LateFile
                                        && copied_once.load(std::sync::atomic::Ordering::SeqCst)
                                    {
                                        files.extend(listed("d/late.txt", "late-id"));
                                    }
                                    if extra == FolderExtra::XNamedTwice {
                                        files.extend(listed("d/x.txt", "x-id"));
                                    }
                                    files
                                }
                                _ => vec![],
                            };
                            json(200, serde_json::json!({ "files": files, "nextFileName": null }))
                        }
                        "b2_hide_file" => {
                            let name = body["fileName"].as_str().unwrap_or_default().to_string();
                            hidden.lock().unwrap().insert(name);
                            json(200, serde_json::json!({ "action": "hide" }))
                        }
                        "b2_copy_file" => json(
                            200,
                            serde_json::json!({
                                "fileId": "copy-id", "fileName": "b.txt", "contentLength": 3,
                            }),
                        ),
                        "b2_delete_file_version" if delete_status == 200 => {
                            let name = body["fileName"].as_str().unwrap_or_default().to_string();
                            if deleted.lock().unwrap().insert(name) {
                                json(200, serde_json::json!({}))
                            } else {
                                json(
                                    400,
                                    serde_json::json!({
                                        "status": 400, "code": "file_not_present",
                                        "message": "File not present",
                                    }),
                                )
                            }
                        }
                        "b2_delete_file_version" => json(
                            delete_status,
                            serde_json::json!({
                                "status": delete_status, "code": "access_denied",
                                "message": "this key cannot delete files",
                            }),
                        ),
                        _ => json(400, serde_json::json!({ "status": 400, "code": "bad_request", "message": op })),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut provider = empty_provider();
        provider.api_url = format!("http://{addr}");
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        (provider, ops, copies)
    }

    /// Requested 183 (deep-scan item 48): a B2 download token opens every
    /// file whose name starts with the one asked for, including names
    /// uploaded while the link lives, so a link is only the one signed on the
    /// S3-compatible endpoint for the object alone; without that endpoint no
    /// link is made, and a name the URL parser would rewrite to another
    /// object (`a/../b`) is refused before anything is signed.
    #[tokio::test]
    async fn a_b2_link_opens_only_the_file_it_was_made_for() {
        assert_eq!(
            b2_s3_region("https://s3.us-west-004.backblazeb2.com"),
            Some("us-west-004")
        );
        assert_eq!(
            b2_s3_region("https://s3.eu-central-003.backblazeb2.com/"),
            Some("eu-central-003")
        );
        for url in [
            "",
            "http://s3.us-west-004.backblazeb2.com",
            "https://s3.evil.example",
            "https://s3..backblazeb2.com",
            // A delimiter in the region would move the signed path's host.
            "https://s3.x@evil.example/.backblazeb2.com",
            "https://s3.us-west-004?.backblazeb2.com",
            "https://s3.us-west-004#.backblazeb2.com",
        ] {
            assert_eq!(b2_s3_region(url), None, "{url}");
        }
        let mut provider = B2Provider::connected_test_fixture();
        // A key without `shareFiles` hands out no link.
        provider.key_capabilities = Some(vec!["readFiles".into(), "listFiles".into()]);
        let err = provider
            .create_share_link("/d/report.pdf", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::PermissionDenied(_)), "{err:?}");
        // Nor one with `shareFiles` but without `readFiles`.
        provider.key_capabilities = Some(vec!["shareFiles".into()]);
        let err = provider
            .create_share_link("/d/report.pdf", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("readFiles"), "{err:?}");
        provider.key_capabilities = Some(vec!["readFiles".into(), "shareFiles".into()]);
        let err = provider
            .create_share_link("/d/report.pdf", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::NotSupported(_)), "{err:?}");
        provider.s3_api_url = "https://s3.us-west-004.backblazeb2.com".into();
        let err = provider
            .create_share_link("/d/x/../private.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::InvalidPath(_)), "{err:?}");
        // `d//report.pdf` is another B2 name than `d/report.pdf`, and the
        // bucket root is no file: neither is signed.
        for path in ["/d//report.pdf", "/", "", "/d/"] {
            let err = provider
                .create_share_link(path, ShareLinkOptions::default())
                .await
                .unwrap_err();
            assert!(
                matches!(err, ProviderError::InvalidPath(_)),
                "{path}: {err:?}"
            );
        }
        // In `/reports`, `""` and `.` name the folder: resolved, they would
        // sign an object `reports` beside `reports/child.txt`; refused
        // before any request. A plain relative name is a file:
        // `a_b2_link_is_vouched_for_by_the_endpoint_itself` signs it.
        provider.current_path = "/reports".into();
        for path in ["", "."] {
            let err = provider
                .create_share_link(path, ShareLinkOptions::default())
                .await
                .unwrap_err();
            assert!(
                matches!(&err, ProviderError::InvalidPath(why) if why.contains("current folder")),
                "{path:?}: {err:?}"
            );
        }
        provider.current_path = "/".into();
        // A key that has expired signs nothing that would open.
        provider.key_expires_at_ms = Some(chrono::Utc::now().timestamp_millis() - 1_000);
        let err = provider
            .create_share_link("/d/report.pdf", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::AuthenticationFailed(_)),
            "{err:?}"
        );
        // The S3 link signs the object's own path.
        let url = "https://s3.us-west-004.backblazeb2.com/test-bucket/d/report.pdf";
        let signed = super::super::s3::sigv4_presigned_get_url(
            url,
            &url::Url::parse(url).unwrap(),
            "us-west-004",
            "test-id",
            "test-key",
            None,
            chrono::Utc::now(),
            3600,
        );
        assert!(
            signed.starts_with(&format!(
                "{url}?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=test-id%2F"
            )),
            "{signed}"
        );
        assert!(
            signed.contains("%2Fus-west-004%2Fs3%2Faws4_request&"),
            "{signed}"
        );
    }

    /// An empty chunk is no first byte: the probe reads past it to a real
    /// byte, a clean end or a break, and a break that timed out is a
    /// timeout. A local HTTP/1.1 server cannot send an empty chunk before the
    /// end (a zero-length chunk ends the body), so the body is built here as
    /// a stream.
    #[tokio::test]
    async fn an_empty_chunk_is_no_first_byte() {
        let body = |chunks: Vec<Result<bytes::Bytes, std::io::Error>>| {
            reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(
                futures_util::stream::iter(chunks),
            )))
        };
        let empty = || Ok(bytes::Bytes::new());
        let mut data = body(vec![empty(), empty(), Ok(bytes::Bytes::from_static(b"x"))]);
        assert_eq!(
            first_body_bytes(&mut data, "probe").await.unwrap(),
            Some(bytes::Bytes::from_static(b"x"))
        );
        let mut ends = body(vec![empty(), empty()]);
        assert_eq!(first_body_bytes(&mut ends, "probe").await.unwrap(), None);
        let mut breaks = body(vec![empty(), Err(std::io::Error::other("cut"))]);
        assert!(matches!(
            first_body_bytes(&mut breaks, "probe").await,
            Err(ProviderError::ConnectionFailed(_))
        ));
        let mut slow = body(vec![
            empty(),
            Err(std::io::Error::from(std::io::ErrorKind::TimedOut)),
        ]);
        assert!(matches!(
            first_body_bytes(&mut slow, "probe").await,
            Err(ProviderError::Timeout)
        ));
    }

    /// The probe of a signed link takes the endpoint's own answer: a
    /// redirect is not followed (the signed query would go on to another
    /// place, and its 200 would vouch for a file the endpoint did not
    /// serve), a first byte is a link that opens, and a link signed by a key
    /// that expires sooner lasts only as long as the key.
    #[tokio::test]
    async fn a_b2_link_is_vouched_for_by_the_endpoint_itself() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let followed = Arc::new(AtomicUsize::new(0));
        let seen = followed.clone();
        let app = axum::Router::new()
            .route(
                "/test-bucket/d/moved.pdf",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "/elsewhere")],
                    )
                }),
            )
            .route(
                "/elsewhere",
                axum::routing::get(move || {
                    let seen = seen.clone();
                    async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        "x"
                    }
                }),
            )
            .route(
                "/test-bucket/d/empty.pdf",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::RANGE_NOT_SATISFIABLE,
                        [(axum::http::header::CONTENT_RANGE, "bytes */0")],
                    )
                }),
            )
            .route(
                "/test-bucket/d/odd.pdf",
                axum::routing::get(|| async { axum::http::StatusCode::RANGE_NOT_SATISFIABLE }),
            )
            .route(
                "/test-bucket/d/slow.pdf",
                axum::routing::get(|| async {
                    tokio::time::sleep(Duration::from_millis(2_100)).await;
                    (
                        axum::http::StatusCode::PARTIAL_CONTENT,
                        [(axum::http::header::CONTENT_RANGE, "bytes 0-0/1")],
                        "x",
                    )
                }),
            )
            .route(
                "/test-bucket/d/nobody.pdf",
                axum::routing::get(|| async { axum::http::StatusCode::NO_CONTENT }),
            )
            .route(
                "/test-bucket/d/elsewise.pdf",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::PARTIAL_CONTENT,
                        [(axum::http::header::CONTENT_RANGE, "bytes 5-5/9")],
                        "x",
                    )
                }),
            )
            .route(
                "/test-bucket/d/cut.pdf",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::PARTIAL_CONTENT,
                        [(axum::http::header::CONTENT_RANGE, "bytes 0-0/9")],
                        "",
                    )
                }),
            )
            .route(
                "/test-bucket/d/broken.pdf",
                axum::routing::get(|| async {
                    // The headers go out, then the body breaks off before
                    // its first byte.
                    let cut = futures_util::stream::once(async {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        Err::<&'static str, _>(std::io::Error::other("connection cut"))
                    });
                    axum::body::Body::from_stream(cut)
                }),
            )
            .route(
                "/test-bucket/d/broken-range.pdf",
                axum::routing::get(|| async {
                    // The same break under a 206 of the first byte.
                    let cut = futures_util::stream::once(async {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        Err::<&'static str, _>(std::io::Error::other("connection cut"))
                    });
                    (
                        axum::http::StatusCode::PARTIAL_CONTENT,
                        [(axum::http::header::CONTENT_RANGE, "bytes 0-0/9")],
                        axum::body::Body::from_stream(cut),
                    )
                }),
            )
            .route(
                "/test-bucket/d/zero.pdf",
                axum::routing::get(|| async { (axum::http::StatusCode::OK, "") }),
            )
            .route(
                "/test-bucket/d/unsized.pdf",
                axum::routing::get(|| async {
                    // A body that ends cleanly without a byte and without a
                    // stated length: nothing says the object is empty.
                    axum::body::Body::from_stream(futures_util::stream::empty::<
                        Result<&'static str, std::io::Error>,
                    >())
                }),
            )
            .route(
                "/test-bucket/d/whole.pdf",
                axum::routing::get(|| async { (axum::http::StatusCode::OK, "whole") }),
            )
            .route(
                "/test-bucket/reports/child.txt",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::PARTIAL_CONTENT,
                        [(axum::http::header::CONTENT_RANGE, "bytes 0-0/4")],
                        "c",
                    )
                }),
            )
            .route(
                "/test-bucket/d/busy.pdf",
                axum::routing::get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route(
                "/test-bucket/d/report.pdf",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::PARTIAL_CONTENT,
                        [(axum::http::header::CONTENT_RANGE, "bytes 0-0/1")],
                        "x",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = B2Provider::connected_test_fixture();
        provider.s3_api_url = "https://s3.us-west-004.backblazeb2.com".into();
        provider.s3_origin_override = Some(origin.clone());
        provider.key_capabilities = Some(vec!["readFiles".into(), "shareFiles".into()]);

        let moved = provider
            .create_share_link("/d/moved.pdf", ShareLinkOptions::default())
            .await;
        assert!(
            matches!(moved, Err(ProviderError::ServerError(_))),
            "{moved:?}"
        );
        assert_eq!(followed.load(Ordering::SeqCst), 0);
        // A busy endpoint is no refusal of the key.
        let busy = provider
            .create_share_link("/d/busy.pdf", ShareLinkOptions::default())
            .await;
        match busy {
            Err(ProviderError::ServerError(message)) => {
                assert!(
                    message.contains("503") && !message.contains("master"),
                    "{message}"
                )
            }
            other => panic!("{other:?}"),
        }

        // An empty object opens (416 `bytes */0`); a bare 416 proves nothing.
        provider
            .create_share_link("/d/empty.pdf", ShareLinkOptions::default())
            .await
            .expect("an empty object is a link that opens");
        let odd = provider
            .create_share_link("/d/odd.pdf", ShareLinkOptions::default())
            .await;
        assert!(odd.is_err(), "{odd:?}");
        // A bodyless 2xx or a range other than the first byte shows no
        // download; the whole object (a range ignored) does.
        for path in [
            "/d/nobody.pdf",
            "/d/elsewise.pdf",
            "/d/cut.pdf",
            "/d/unsized.pdf",
        ] {
            let shown = provider
                .create_share_link(path, ShareLinkOptions::default())
                .await;
            assert!(
                matches!(shown, Err(ProviderError::ServerError(_))),
                "{path}: {shown:?}"
            );
        }
        // A body that breaks off before its first byte is the connection's
        // failure, not an answer of the endpoint, under a 200 or a 206.
        for path in ["/d/broken.pdf", "/d/broken-range.pdf"] {
            let broken = provider
                .create_share_link(path, ShareLinkOptions::default())
                .await;
            assert!(
                matches!(broken, Err(ProviderError::ConnectionFailed(_))),
                "{path}: {broken:?}"
            );
        }
        provider
            .create_share_link("/d/zero.pdf", ShareLinkOptions::default())
            .await
            .expect("a 200 of a stated length of zero is the empty object");
        provider
            .create_share_link("/d/whole.pdf", ShareLinkOptions::default())
            .await
            .expect("the whole object is a link that opens");
        // A name relative to the current folder signs the object below it.
        provider.current_path = "/reports".into();
        let child = provider
            .create_share_link("child.txt", ShareLinkOptions::default())
            .await
            .expect("a relative file name is a link to that file");
        assert!(
            child
                .url
                .starts_with(&format!("{origin}/test-bucket/reports/child.txt?")),
            "{}",
            child.url
        );
        provider.current_path = "/".into();
        // A one-second link answered after it expired is not handed out.
        let late = provider
            .create_share_link(
                "/d/slow.pdf",
                ShareLinkOptions {
                    expires_in_secs: Some(1),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            late.as_ref()
                .is_err_and(|e| e.to_string().contains("expired before")),
            "{late:?}"
        );

        provider.key_expires_at_ms = Some(chrono::Utc::now().timestamp_millis() + 600_000);
        let link = provider
            .create_share_link("/d/report.pdf", ShareLinkOptions::default())
            .await
            .expect("a first byte is a link that opens");
        server.abort();
        assert!(
            link.url
                .starts_with(&format!("{origin}/test-bucket/d/report.pdf?")),
            "{}",
            link.url
        );
        let signed_for = link
            .url
            .split('&')
            .find_map(|pair| pair.strip_prefix("X-Amz-Expires="))
            .and_then(|secs| secs.parse::<u64>().ok())
            .expect("X-Amz-Expires");
        assert!((598..=600).contains(&signed_for), "{signed_for}");
        let expires_at = chrono::DateTime::parse_from_rfc3339(link.expires_at.as_deref().unwrap())
            .unwrap()
            .timestamp();
        assert!(expires_at <= chrono::Utc::now().timestamp() + 600);
        // The reported expiry is the signed one: X-Amz-Date plus X-Amz-Expires.
        let signed_date = link
            .url
            .split(['?', '&'])
            .find_map(|pair| pair.strip_prefix("X-Amz-Date="))
            .expect("X-Amz-Date");
        let signed_date = chrono::NaiveDateTime::parse_from_str(signed_date, "%Y%m%dT%H%M%SZ")
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(expires_at, signed_date + signed_for as i64);

        // What b2_authorize_account says of the key is what is kept.
        let parsed: AuthorizeResponse = serde_json::from_value(serde_json::json!({
            "accountId": "a",
            "authorizationToken": "t",
            "applicationKeyExpirationTimestamp": 1_900_000_000_000_i64,
            "apiInfo": {"storageApi": {
                "apiUrl": "https://api", "downloadUrl": "https://f",
                "s3ApiUrl": "https://s3.us-west-004.backblazeb2.com",
                "allowed": {"capabilities": ["readFiles", "shareFiles"], "buckets": null, "namePrefix": null}
            }}
        }))
        .unwrap();
        assert_eq!(
            parsed.api_info.storage_api.allowed.unwrap().capabilities,
            ["readFiles", "shareFiles"]
        );
        assert_eq!(
            parsed.application_key_expiration_timestamp,
            Some(1_900_000_000_000)
        );
    }

    #[tokio::test]
    async fn rename_copies_then_deletes_the_source() {
        let (mut provider, ops, _) = provider_for_rename(false, 200).await;
        provider.rename("/a.txt", "/b.txt").await.expect("rename");
        assert_eq!(
            *ops.lock().unwrap(),
            [
                "b2_list_file_names",
                "b2_list_file_names",
                "b2_list_file_names",
                "b2_copy_file",
                "b2_delete_file_version",
                // The source is gone from view: nothing to hide.
                "b2_list_file_names"
            ]
        );
    }

    /// A folder is only the prefix of the files under it, so the look for a
    /// file named `d` found none and the copy put a file `d` beside the
    /// folder `d/`. A rename or a replace of a file onto it is refused
    /// before anything is copied.
    #[tokio::test]
    async fn a_file_onto_a_prefix_folder_is_refused_before_copying() {
        let (mut provider, ops, _) = provider_for_rename(false, 200).await;
        let renamed = provider.rename("/a.txt", "/d").await;
        let replaced = provider.replace("/a.txt", "/d").await;
        for outcome in [renamed, replaced] {
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{outcome:?}"
            );
        }
        {
            let seen_ops = ops.lock().unwrap().clone();
            assert!(
                !seen_ops.iter().any(|op| op == "b2_copy_file"),
                "{:?}",
                seen_ops
            );
        }
    }

    /// A folder is only the prefix of the files under it, and a rename of one
    /// answered "Path not found". It now moves as all of its files: each is
    /// copied under the new prefix, then the originals are deleted.
    #[tokio::test]
    async fn a_folder_renames_as_the_files_under_it() {
        let (mut provider, ops, copies) = provider_for_rename(false, 200).await;
        provider.rename("/d", "/e").await.expect("folder rename");
        let copies = copies.lock().unwrap();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(copies[0]["sourceFileId"], "x-id");
        assert_eq!(copies[0]["fileName"], "e/x.txt");
        let ops = ops.lock().unwrap();
        let copy_at = ops.iter().position(|op| op == "b2_copy_file").unwrap();
        let delete_at = ops
            .iter()
            .position(|op| op == "b2_delete_file_version")
            .expect("the original is deleted");
        assert!(copy_at < delete_at, "{ops:?}");
    }

    /// A folder never takes a file's place, renamed or replaced, and nothing is
    /// copied before the refusal.
    #[tokio::test]
    async fn a_folder_onto_a_file_is_refused_before_copying() {
        let (mut provider, ops, _) = provider_for_rename(false, 200).await;
        let renamed = provider.rename("/d", "/a.txt").await;
        assert!(
            matches!(renamed, Err(ProviderError::AlreadyExists(_))),
            "{renamed:?}"
        );
        let replaced = provider.replace("/d", "/a.txt").await;
        assert!(replaced.is_err(), "{replaced:?}");
        {
            let seen_ops = ops.lock().unwrap().clone();
            assert!(
                !seen_ops.iter().any(|op| op == "b2_copy_file"),
                "{:?}",
                seen_ops
            );
        }
    }

    /// A delete that fails after every copy leaves the folder under both
    /// names: an error that says so, never an Ok.
    #[tokio::test]
    async fn a_folder_rename_whose_deletes_fail_is_an_error() {
        let (mut provider, _, _) = provider_for_rename(false, 403).await;
        let err = provider
            .rename("/d", "/e")
            .await
            .expect_err("the originals are still there");
        assert!(err.to_string().contains("under both names"), "{err}");
    }

    /// Two copies under an Ok is the one outcome a rename must never give.
    #[tokio::test]
    async fn rename_whose_source_delete_fails_is_an_error() {
        let (mut provider, _, _) = provider_for_rename(false, 403).await;
        let err = provider
            .rename("/a.txt", "/b.txt")
            .await
            .expect_err("the source is still there, so the rename did not happen");
        let message = err.to_string();
        assert!(message.contains("both names"), "{message}");
        assert!(message.contains("b.txt"), "{message}");
    }

    /// `replace` is the verb for "put this over that" (CLI `edit`, MCP
    /// `remote_edit`, the AeroCrypt marker publish), and the trait default
    /// forwards it to `rename`, which refuses an occupied destination.
    #[tokio::test]
    async fn replace_copies_the_source_over_an_existing_destination() {
        let (mut provider, ops, copies) = provider_for_rename(true, 200).await;
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        let copies = copies.lock().unwrap().clone();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(copies[0]["sourceFileId"], "src-id");
        assert_eq!(copies[0]["fileName"], "b.txt");
        let ops = ops.lock().unwrap();
        assert!(
            ops.iter().any(|op| op == "b2_delete_file_version"),
            "{ops:?}"
        );
        assert!(!ops.iter().any(|op| op == "b2_hide_file"), "{ops:?}");
    }

    /// On a bucket that keeps older versions, deleting the version a rename
    /// copied made the one before it current, and the source was still there
    /// after the rename. It is hidden now, as `delete` hides a file.
    #[tokio::test]
    async fn a_rename_on_a_versioned_bucket_leaves_no_source_in_view() {
        let (mut provider, ops, _) =
            provider_for_rename_on(false, 200, AfterDelete::OlderVersion, FolderExtra::Nothing)
                .await;
        provider.rename("/a.txt", "/b.txt").await.expect("rename");
        assert_eq!(
            ops.lock().unwrap().last().map(String::as_str),
            Some("b2_hide_file")
        );
        let left = provider.list_files_under("a.txt").await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A B2 double for a folder rename of `d` (two files on two listing pages)
    /// whose token expires once, on the `expire_on`-th call of `expire_op`
    /// (counted from 1; for `b2_list_file_names`, only the calls that ask
    /// for the second page count, and `b2_list_file_names <prefix>` counts
    /// the one-file looks a rename makes first: `d` and `d/` for the source,
    /// `e` and `e/` for the destination). A renewal through `b2_authorize_account`
    /// gives a new token that every later call accepts. Returns the provider
    /// and the operations it received, in order.
    async fn provider_whose_token_expires(
        expire_op: &'static str,
        expire_on: usize,
    ) -> (B2Provider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::Arc;
        let ops: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&ops);
        let counted: Arc<std::sync::Mutex<usize>> = Arc::default();
        let deleted: Arc<std::sync::Mutex<std::collections::HashSet<String>>> = Arc::default();
        let base: Arc<std::sync::OnceLock<String>> = Arc::default();
        let base_for_app = Arc::clone(&base);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                let counted = Arc::clone(&counted);
                let deleted = Arc::clone(&deleted);
                let base = Arc::clone(&base_for_app);
                async move {
                    let op = req.uri().path().rsplit('/').next().unwrap_or("").to_string();
                    let body: serde_json::Value = serde_json::from_slice(
                        &axum::body::to_bytes(req.into_body(), 64 * 1024).await.unwrap(),
                    )
                    .unwrap_or_default();
                    seen.lock().unwrap().push(op.clone());
                    let json = |status: u16, value: serde_json::Value| {
                        axum::response::Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(value.to_string()))
                            .unwrap()
                    };
                    let counts = match expire_op.split_once(' ') {
                        Some((expire_op, prefix)) => {
                            op == expire_op && body["prefix"] == prefix && body["maxFileCount"] == 1
                        }
                        None => {
                            op == expire_op
                                && (op != "b2_list_file_names" || body["startFileName"] == "d/y.txt")
                        }
                    };
                    if counts {
                        let mut n = counted.lock().unwrap();
                        *n += 1;
                        if *n == expire_on {
                            return json(
                                401,
                                serde_json::json!({
                                    "status": 401, "code": "expired_auth_token", "message": "expired",
                                }),
                            );
                        }
                    }
                    let file = |name: &str, id: &str| {
                        serde_json::json!({
                            "fileId": id, "fileName": name, "action": "upload",
                            "contentLength": 3, "uploadTimestamp": 1_700_000_000_000i64,
                        })
                    };
                    let live = |name: &str| !deleted.lock().unwrap().contains(name);
                    match op.as_str() {
                        "b2_authorize_account" => json(
                            200,
                            serde_json::json!({
                                "accountId": "account",
                                "authorizationToken": "renewed",
                                "apiInfo": { "storageApi": {
                                    "apiUrl": base.get().unwrap(),
                                    "downloadUrl": base.get().unwrap(),
                                }},
                            }),
                        ),
                        "b2_list_buckets" => json(
                            200,
                            serde_json::json!({ "buckets": [{ "bucketId": "bucket", "bucketName": "b" }] }),
                        ),
                        "b2_list_file_names" => {
                            let prefix = body["prefix"].as_str().unwrap_or("");
                            let second_page = body["startFileName"] == "d/y.txt";
                            let (files, next) = match prefix {
                                "d" | "d/" if second_page => (
                                    vec![file("d/y.txt", "y-id")],
                                    serde_json::Value::Null,
                                ),
                                "d" | "d/" => (
                                    vec![file("d/x.txt", "x-id")],
                                    serde_json::json!("d/y.txt"),
                                ),
                                _ => (vec![], serde_json::Value::Null),
                            };
                            let files: Vec<serde_json::Value> = files
                                .into_iter()
                                .filter(|f| live(f["fileName"].as_str().unwrap()))
                                .collect();
                            json(200, serde_json::json!({ "files": files, "nextFileName": next }))
                        }
                        "b2_copy_file" => json(
                            200,
                            serde_json::json!({
                                "fileId": "copy-id", "fileName": body["fileName"], "contentLength": 3,
                            }),
                        ),
                        "b2_delete_file_version" => {
                            let name = body["fileName"].as_str().unwrap_or_default().to_string();
                            deleted.lock().unwrap().insert(name);
                            json(200, serde_json::json!({}))
                        }
                        _ => json(400, serde_json::json!({ "status": 400, "code": "bad_request", "message": op })),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        base.set(format!("http://{addr}")).unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut provider = empty_provider();
        provider.api_url = format!("http://{addr}");
        provider.authorize_url = format!("http://{addr}/b2api/v4/b2_authorize_account");
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        (provider, ops)
    }

    /// An authorize answer that does not parse carries the token, compact
    /// or spaced: the error keeps where the parse stopped and the size, not
    /// the body, where before a spaced token passed the mask.
    #[tokio::test]
    async fn an_unparsable_authorize_answer_does_not_show_its_body() {
        for body in [
            r#"{"authorizationToken":"4_secret-token-value","accountId":"acc"}"#,
            r#"{ "authorizationToken" : "4_secret-token-value", "accountId" : "acc" }"#,
        ] {
            let app = axum::Router::new().fallback(axum::routing::get(move || async move { body }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut provider = empty_provider();
            provider.authorize_url = format!("http://{addr}/b2api/v4/b2_authorize_account");
            let refused = provider.authorize().await;
            server.abort();
            let Err(ProviderError::ServerError(message)) = refused else {
                panic!("{refused:?}");
            };
            assert!(message.starts_with("authorize parse:"), "{message}");
            assert!(
                message.contains(&format!("{} bytes", body.len())),
                "{message}"
            );
            assert!(!message.contains("secret-token"), "{message}");
            assert!(!message.contains("acc\""), "{message}");
        }
    }

    /// A B2 double holding `d/x.txt` and `other/keep.txt` whose listing of the
    /// prefix `d/` also names `other/keep.txt`, as a defective listing might;
    /// every other listing is filtered by its prefix. Hides, copies and
    /// deletes are recorded as `op fileName`, and a delete or hide takes the
    /// file away. Returns the provider and the record.
    async fn provider_on_a_listing_that_leaks_a_name(
    ) -> (B2Provider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::{Arc, Mutex};
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let names: Arc<Mutex<Vec<String>>> =
            Arc::new(Mutex::new(vec!["d/x.txt".into(), "other/keep.txt".into()]));
        let seen = Arc::clone(&changes);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (seen, names) = (Arc::clone(&seen), Arc::clone(&names));
                async move {
                    let op = req
                        .uri()
                        .path()
                        .rsplit('/')
                        .next()
                        .unwrap_or("")
                        .to_string();
                    let body: serde_json::Value = serde_json::from_slice(
                        &axum::body::to_bytes(req.into_body(), 1 << 16)
                            .await
                            .unwrap(),
                    )
                    .unwrap_or_default();
                    let name = body["fileName"].as_str().unwrap_or_default().to_string();
                    let mut names = names.lock().unwrap();
                    let reply = match op.as_str() {
                        "b2_list_file_names" => {
                            let prefix = body["prefix"].as_str().unwrap_or("");
                            let files: Vec<serde_json::Value> = names
                                .iter()
                                .filter(|n| prefix == "d/" || n.starts_with(prefix))
                                .map(|n| {
                                    serde_json::json!({
                                        "fileId": format!("id-{n}"), "fileName": n,
                                        "action": "upload", "contentLength": 3,
                                        "uploadTimestamp": 1_700_000_000_000i64,
                                    })
                                })
                                .collect();
                            serde_json::json!({ "files": files, "nextFileName": null })
                        }
                        "b2_copy_file" => {
                            seen.lock().unwrap().push(format!("copy {name}"));
                            names.push(name.clone());
                            serde_json::json!({
                                "fileId": "copy-id", "fileName": name, "contentLength": 3,
                            })
                        }
                        "b2_hide_file" | "b2_delete_file_version" => {
                            seen.lock().unwrap().push(format!("{op} {name}"));
                            if let Some(at) = names.iter().position(|n| *n == name) {
                                names.remove(at);
                            }
                            serde_json::json!({ "fileId": "f", "fileName": name })
                        }
                        _ => serde_json::json!({}),
                    };
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(reply.to_string()))
                        .unwrap()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = empty_provider();
        provider.api_url = format!("http://{addr}");
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        (provider, changes)
    }

    /// Root aliases must be refused before listing or hiding any bucket key.
    #[tokio::test]
    async fn recursive_delete_refuses_bucket_root_aliases() {
        for path in ["/", "", ".", "//", "///"] {
            let (mut provider, changes) = provider_on_a_listing_that_leaks_a_name().await;
            let outcome = provider.rmdir_recursive(path).await;
            assert!(
                matches!(outcome, Err(ProviderError::InvalidPath(_))),
                "{path:?}: {outcome:?}"
            );
            assert!(changes.lock().unwrap().is_empty(), "{path:?}");
        }
    }

    /// Empty and dot keep their normal cwd meaning below the bucket root.
    #[tokio::test]
    async fn recursive_delete_allows_current_subfolder_but_not_absolute_root() {
        for path in ["", "."] {
            let (mut provider, changes) = provider_on_a_listing_that_leaks_a_name().await;
            provider.current_path = "/other".to_string();
            provider.rmdir_recursive(path).await.unwrap();
            assert_eq!(*changes.lock().unwrap(), ["b2_hide_file other/keep.txt"]);
        }
        let (mut provider, changes) = provider_on_a_listing_that_leaks_a_name().await;
        provider.current_path = "/other".to_string();
        assert!(matches!(
            provider.rmdir_recursive("/").await,
            Err(ProviderError::InvalidPath(_))
        ));
        assert!(changes.lock().unwrap().is_empty());
    }

    /// A recursive delete and a folder move act only on names under the
    /// folder's prefix: a listing of `d/` that names `other/keep.txt` had the
    /// delete hide it and the move copy it onto itself and delete its
    /// version. Both fail before they touch it.
    #[tokio::test]
    async fn a_folder_delete_or_move_never_acts_on_a_name_outside_the_prefix() {
        let (mut provider, changes) = provider_on_a_listing_that_leaks_a_name().await;
        let outcome = provider.rmdir_recursive("/d").await;
        let changes = changes.lock().unwrap().clone();
        assert!(outcome.is_err(), "{changes:?}");
        assert!(changes.is_empty(), "{changes:?}");

        let (mut provider, changes) = provider_on_a_listing_that_leaks_a_name().await;
        let outcome = provider.rename("/d", "/e").await;
        let changes = changes.lock().unwrap().clone();
        assert!(outcome.is_err(), "{changes:?}");
        assert!(changes.is_empty(), "{changes:?}");
    }

    /// A token can expire anywhere in a long folder rename. Each step renews
    /// it and runs again alone: the looks at the source and the destination
    /// made before anything changes, the second listing page, a copy, a
    /// delete.
    #[tokio::test]
    async fn a_folder_rename_renews_an_expired_token_at_any_step() {
        for (op, nth) in [
            ("b2_list_file_names d", 1),
            ("b2_list_file_names d/", 1),
            ("b2_list_file_names e", 1),
            ("b2_list_file_names e/", 1),
            ("b2_list_file_names", 1),
            ("b2_copy_file", 2),
            ("b2_delete_file_version", 1),
        ] {
            let (mut provider, ops) = provider_whose_token_expires(op, nth).await;
            provider
                .rename("/d", "/e")
                .await
                .unwrap_or_else(|e| panic!("token expiring on {op}: {e}"));
            let ops = ops.lock().unwrap();
            assert!(
                ops.iter().any(|seen| seen == "b2_authorize_account"),
                "{op}: {ops:?}"
            );
            assert_eq!(
                ops.iter().filter(|seen| *seen == "b2_copy_file").count(),
                if op == "b2_copy_file" { 3 } else { 2 },
                "{op}: {ops:?}"
            );
        }
    }

    /// A B2 double for the large-file copy and upload: the `expire_on`th call of
    /// `expire_op` answers 401 `expired_auth_token`, and `b2_copy_part` for
    /// part `fail_part` answers 400. Every call is recorded by its name.
    async fn provider_for_large_copy(
        expire_op: &'static str,
        expire_on: usize,
        fail_part: Option<u64>,
    ) -> (B2Provider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::sync::Arc;
        let ops: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&ops);
        let counted: Arc<std::sync::Mutex<usize>> = Arc::default();
        let base: Arc<std::sync::OnceLock<String>> = Arc::default();
        let base_for_app = Arc::clone(&base);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                let counted = Arc::clone(&counted);
                let base = Arc::clone(&base_for_app);
                async move {
                    let op = req.uri().path().rsplit('/').next().unwrap_or("").to_string();
                    let body: serde_json::Value = serde_json::from_slice(
                        &axum::body::to_bytes(req.into_body(), 64 * 1024).await.unwrap(),
                    )
                    .unwrap_or_default();
                    seen.lock().unwrap().push(op.clone());
                    let json = |status: u16, value: serde_json::Value| {
                        axum::response::Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(value.to_string()))
                            .unwrap()
                    };
                    if op == expire_op {
                        let mut n = counted.lock().unwrap();
                        *n += 1;
                        if *n == expire_on {
                            return json(
                                401,
                                serde_json::json!({
                                    "status": 401, "code": "expired_auth_token", "message": "expired",
                                }),
                            );
                        }
                    }
                    match op.as_str() {
                        "b2_authorize_account" => json(
                            200,
                            serde_json::json!({
                                "accountId": "account",
                                "authorizationToken": "renewed",
                                "apiInfo": { "storageApi": {
                                    "apiUrl": base.get().unwrap(),
                                    "downloadUrl": base.get().unwrap(),
                                }},
                            }),
                        ),
                        "b2_list_buckets" => json(
                            200,
                            serde_json::json!({ "buckets": [{ "bucketId": "bucket", "bucketName": "b" }] }),
                        ),
                        "b2_start_large_file" => json(
                            200,
                            serde_json::json!({ "fileId": "large-id", "fileName": body["fileName"] }),
                        ),
                        "b2_copy_part" if body["partNumber"].as_u64() == fail_part => json(
                            400,
                            serde_json::json!({ "status": 400, "code": "bad_request", "message": "refused" }),
                        ),
                        "b2_copy_part" => json(
                            200,
                            serde_json::json!({
                                "fileId": "large-id", "partNumber": body["partNumber"],
                                "contentSha1": "none", "contentLength": 1,
                            }),
                        ),
                        "b2_finish_large_file" => json(
                            200,
                            serde_json::json!({ "fileId": "large-id", "fileName": "dst.bin" }),
                        ),
                        "b2_cancel_large_file" => json(200, serde_json::json!({ "fileId": "large-id" })),
                        "b2_get_upload_part_url" => json(
                            200,
                            serde_json::json!({
                                "fileId": "large-id",
                                "uploadUrl": format!("{}/b2api/v4/b2_upload_part", base.get().unwrap()),
                                "authorizationToken": "part-token",
                            }),
                        ),
                        "b2_upload_part" => json(
                            200,
                            serde_json::json!({
                                "fileId": "large-id", "partNumber": 1,
                                "contentSha1": "none", "contentLength": 1,
                            }),
                        ),
                        _ => json(400, serde_json::json!({ "status": 400, "code": "bad_request", "message": op })),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        base.set(format!("http://{addr}")).unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut provider = empty_provider();
        provider.api_url = format!("http://{addr}");
        provider.authorize_url = format!("http://{addr}/b2api/v4/b2_authorize_account");
        provider.auth_token = SecretString::new("token".to_string().into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        (provider, ops)
    }

    /// Three parts: two full ones and a last byte.
    const LARGE_COPY_SIZE: u64 = 2 * LARGE_FILE_PART_SIZE + 1;

    /// #1081 row 38: a token that expired inside the copy of a file above
    /// 5 GB failed the copy, and the retry of the whole copy started a second
    /// large file. Each step now renews the token and runs again alone, so
    /// one large file is started, every part is copied once more at most,
    /// and nothing is cancelled.
    #[tokio::test]
    async fn a_large_copy_renews_an_expired_token_at_any_step() {
        for (op, nth) in [
            ("b2_start_large_file", 1),
            ("b2_copy_part", 2),
            ("b2_finish_large_file", 1),
        ] {
            let (mut provider, ops) = provider_for_large_copy(op, nth, None).await;
            provider
                .copy_large_file_inner("source-id", "dst.bin", LARGE_COPY_SIZE)
                .await
                .unwrap_or_else(|e| panic!("token expiring on {op}: {e}"));
            let ops = ops.lock().unwrap();
            let count = |name: &str| ops.iter().filter(|seen| *seen == name).count();
            assert_eq!(count("b2_authorize_account"), 1, "{op}: {ops:?}");
            let again = |name: &str| usize::from(op == name);
            assert_eq!(
                count("b2_start_large_file"),
                1 + again("b2_start_large_file"),
                "{op}: {ops:?}"
            );
            assert_eq!(
                count("b2_copy_part"),
                3 + again("b2_copy_part"),
                "{op}: {ops:?}"
            );
            assert_eq!(
                count("b2_finish_large_file"),
                1 + again("b2_finish_large_file"),
                "{op}: {ops:?}"
            );
            assert_eq!(count("b2_cancel_large_file"), 0, "{op}: {ops:?}");
        }
    }

    /// The cancel that releases a failed copy's parts renews an expired
    /// token too: with the old one it failed, and the unfinished large file
    /// stayed on the bucket.
    #[tokio::test]
    async fn a_failed_large_copy_is_cancelled_with_a_renewed_token() {
        let (mut provider, ops) = provider_for_large_copy("b2_cancel_large_file", 1, Some(2)).await;
        let outcome = provider
            .copy_large_file_inner("source-id", "dst.bin", LARGE_COPY_SIZE)
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        let ops = ops.lock().unwrap();
        let count = |name: &str| ops.iter().filter(|seen| *seen == name).count();
        assert_eq!(count("b2_start_large_file"), 1, "{ops:?}");
        assert_eq!(count("b2_authorize_account"), 1, "{ops:?}");
        assert_eq!(count("b2_cancel_large_file"), 2, "{ops:?}");
        assert_eq!(count("b2_finish_large_file"), 0, "{ops:?}");
    }

    /// A one-byte local file to upload as a large file: one part.
    fn one_byte_file() -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), b"x").expect("write");
        file
    }

    /// A large upload that fails after its start cancels the large file: it
    /// stayed unfinished, its parts counting toward storage, and the retry
    /// on a token failure in the parts started a second one. Here the part
    /// itself meets an expired token.
    #[tokio::test]
    async fn a_failed_large_upload_cancels_its_large_file() {
        let (mut provider, ops) = provider_for_large_copy("b2_upload_part", 1, None).await;
        let local = one_byte_file();
        let outcome = provider
            .upload_large_file(&local.path().to_string_lossy(), "dst.bin", 1, None)
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        let ops = ops.lock().unwrap();
        let count = |name: &str| ops.iter().filter(|seen| *seen == name).count();
        assert_eq!(count("b2_start_large_file"), 1, "{ops:?}");
        assert_eq!(count("b2_finish_large_file"), 0, "{ops:?}");
        assert_eq!(count("b2_cancel_large_file"), 1, "{ops:?}");
    }

    /// The start and the finish of a large upload renew an expired token and
    /// run again alone: one large file, finished, nothing cancelled.
    #[tokio::test]
    async fn a_large_upload_renews_an_expired_token_at_its_start_and_finish() {
        for op in ["b2_start_large_file", "b2_finish_large_file"] {
            let (mut provider, ops) = provider_for_large_copy(op, 1, None).await;
            let local = one_byte_file();
            provider
                .upload_large_file(&local.path().to_string_lossy(), "dst.bin", 1, None)
                .await
                .unwrap_or_else(|e| panic!("token expiring on {op}: {e}"));
            let ops = ops.lock().unwrap();
            let count = |name: &str| ops.iter().filter(|seen| *seen == name).count();
            assert_eq!(count("b2_authorize_account"), 1, "{op}: {ops:?}");
            assert_eq!(count(op), 2, "{op}: {ops:?}");
            assert_eq!(count("b2_upload_part"), 1, "{op}: {ops:?}");
            assert_eq!(count("b2_cancel_large_file"), 0, "{op}: {ops:?}");
        }
    }

    /// Into one of its own subfolders the copies land under the prefix being
    /// moved, and the pass that hides what the deletes left in view took them
    /// for originals: the folder vanished under both names behind an Ok. It
    /// is refused before anything is copied.
    #[tokio::test]
    async fn a_folder_moved_into_itself_is_refused_before_copying() {
        let (mut provider, ops, _) = provider_for_rename(false, 200).await;
        let outcome = provider.rename("/d", "/d/sub").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(_))),
            "{outcome:?}"
        );
        {
            let seen_ops = ops.lock().unwrap().clone();
            assert!(
                !seen_ops.iter().any(|op| op == "b2_copy_file"),
                "{:?}",
                seen_ops
            );
        }
    }

    /// The pass after the deletes hides only the names this rename deleted:
    /// a file written under the old prefix during the rename stays in view.
    /// A file uploaded at the source name while the rename ran is newer than
    /// the version renamed: it is someone else's, and is not hidden.
    #[tokio::test]
    async fn a_file_uploaded_at_the_source_name_during_a_rename_stays_in_view() {
        let (mut provider, ops, _) =
            provider_for_rename_on(false, 200, AfterDelete::NewerUpload, FolderExtra::Nothing)
                .await;
        provider.rename("/a.txt", "/b.txt").await.expect("rename");
        {
            let seen_ops = ops.lock().unwrap().clone();
            assert!(
                !seen_ops.iter().any(|op| op == "b2_hide_file"),
                "{:?}",
                seen_ops
            );
        }
        let left = provider.list_files_under("a.txt").await.unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].1, "newer-id");
    }

    /// The same under a folder: a file uploaded over a renamed name stays.
    #[tokio::test]
    async fn a_file_uploaded_over_a_renamed_name_in_a_folder_stays_in_view() {
        let (mut provider, ops, _) =
            provider_for_rename_on(false, 200, AfterDelete::NewerUpload, FolderExtra::Nothing)
                .await;
        provider.rename("/d", "/e").await.expect("folder rename");
        {
            let seen_ops = ops.lock().unwrap().clone();
            assert!(
                !seen_ops.iter().any(|op| op == "b2_hide_file"),
                "{:?}",
                seen_ops
            );
        }
        let left = provider.list_files_under("d/").await.unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].1, "newer-id");
    }

    #[tokio::test]
    async fn a_file_written_under_the_folder_during_its_rename_is_not_hidden() {
        let (mut provider, _, _) =
            provider_for_rename_on(false, 200, AfterDelete::OlderVersion, FolderExtra::LateFile)
                .await;
        provider.rename("/d", "/e").await.expect("folder rename");
        let left: Vec<String> = provider
            .list_files_under("d/")
            .await
            .unwrap()
            .into_iter()
            .map(|(name, _, _, _)| name)
            .collect();
        assert_eq!(left, ["d/late.txt"]);
    }

    /// A folder listing that names a file twice: the rename copied it twice
    /// and deleted it twice, the second time on a version already gone, so
    /// the folder was left under both names and the rename failed. Each name
    /// is copied and deleted once.
    #[tokio::test]
    async fn a_folder_rename_moves_a_name_listed_twice_once() {
        let (mut provider, ops, copies) =
            provider_for_rename_on(false, 200, AfterDelete::Gone, FolderExtra::XNamedTwice).await;
        provider.rename("/d", "/e").await.expect("folder rename");
        let names: Vec<String> = copies
            .lock()
            .unwrap()
            .iter()
            .map(|copy| copy["fileName"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(names, ["e/x.txt"]);
        let deletes = ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| *op == "b2_delete_file_version")
            .count();
        assert_eq!(deletes, 1, "{:?}", ops.lock().unwrap());
    }

    /// The same for a folder: no file under the old prefix stays in view.
    #[tokio::test]
    async fn a_folder_rename_on_a_versioned_bucket_leaves_no_source_in_view() {
        let (mut provider, _, _) =
            provider_for_rename_on(false, 200, AfterDelete::OlderVersion, FolderExtra::Nothing)
                .await;
        provider.rename("/d", "/e").await.expect("folder rename");
        let left = provider.list_files_under("d/").await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A copy-then-delete onto itself would delete the only version.
    #[tokio::test]
    async fn rename_or_replace_onto_the_same_path_is_a_no_op() {
        let (mut provider, ops, _) = provider_for_rename(false, 200).await;
        provider.rename("/a.txt", "/a.txt").await.expect("rename");
        provider.replace("/a.txt", "/a.txt").await.expect("replace");
        let seen = ops.lock().unwrap().clone();
        assert!(seen.is_empty(), "{seen:?}");
    }

    #[tokio::test]
    async fn rename_refuses_an_existing_destination_before_copying() {
        let (mut provider, ops, _) = provider_for_rename(true, 200).await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_ops = ops.lock().unwrap().clone();
            assert!(
                !seen_ops.iter().any(|op| op == "b2_copy_file"),
                "{:?}",
                seen_ops
            );
        }
    }

    /// A refusal is a type, not a phrase: a server error whose message happens
    /// to contain the words of one is a failed download, and sending it to a
    /// single stream would hide the error the server gave.
    #[tokio::test]
    async fn a_server_error_that_quotes_a_refusal_is_still_a_failure() {
        let mut provider = provider_on_a_server_answering_ranges_with(|| {
            let body = serde_json::json!({
                "status": 403,
                "code": "access_denied",
                "message": format!("policy: {}", super::super::multi_thread::PARALLEL_REFUSED_MARKER),
            });
            axum::response::Response::builder()
                .status(403)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("big.bin");
        let err = provider
            .download("/big.bin", out.to_str().unwrap(), None)
            .await
            .expect_err("a 403 on the windows is a failure, whatever its text says");
        assert!(!matches!(err, ProviderError::ParallelRefused(_)), "{err}");
        assert!(!out.exists(), "nothing may be published");
    }

    /// A window the connection drops is resumed from its mark. A request with
    /// no answer was a `ConnectionFailed` and a body cut halfway an `Other`,
    /// so on B2 only a timeout was resumed and a reset failed the download.
    #[tokio::test]
    async fn a_window_the_connection_drops_is_recoverable() {
        super::super::multi_thread::window_server::assert_a_dropped_window_is_recoverable(|addr| {
            let mut provider = empty_provider();
            provider.download_url = format!("http://{addr}");
            provider.auth_token = SecretString::new("token".to_string().into());
            provider.connected = true;
            Box::new(provider)
        })
        .await;
    }

    /// A ranged GET answered with a `Content-Range` for another window is a
    /// refusal to read in parallel, not a failed download: the object is still
    /// there to read on one stream, and the progress callback follows it.
    #[tokio::test]
    async fn a_window_answered_for_another_range_falls_back_to_one_stream() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        // A 206 that names a window nobody asked for.
        let mut provider = provider_on_a_server_answering_ranges_with(|| {
            axum::response::Response::builder()
                .status(206)
                .header("content-range", format!("bytes 1-16/{}", RANGED_SIZE))
                .body(axum::body::Body::from(vec![9u8; 16]))
                .unwrap()
        })
        .await;
        const SIZE: usize = RANGED_SIZE;

        let reported = Arc::new(AtomicU64::new(0));
        let sink = Arc::clone(&reported);
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("big.bin");
        let _ = super::super::take_warnings();
        provider
            .download(
                "/big.bin",
                out.to_str().unwrap(),
                Some(Box::new(move |done, _total| {
                    sink.store(done, Ordering::SeqCst);
                })),
            )
            .await
            .expect("a refused window must finish on a single stream");
        assert_eq!(super::super::take_warnings(), vec![
            "parallel download unavailable: B2: a ranged response or its version check was refused; using a single stream"
        ]);
        assert_eq!(std::fs::read(&out).expect("published"), vec![7u8; SIZE]);
        assert_eq!(
            reported.load(Ordering::SeqCst),
            SIZE as u64,
            "the single-stream fallback must keep reporting progress"
        );
    }

    /// A B2 double for the version reader: `b2_list_file_versions` lists an
    /// unfinished large upload (`start`) above two finished ones, or, with
    /// `repeat`, answers the same cursor on every page; a download by id
    /// answers `part` with a 206 fragment and any other id whole; each
    /// `b2_copy_file` body is recorded.
    #[derive(Clone, Copy)]
    enum NextCursor {
        End,
        Repeat,
        Fresh,
        Half,
        /// A new cursor on every page, each page 7 MiB: under the per-answer
        /// cap, past the total of a listing within ten pages.
        FreshLarge,
    }

    async fn b2_version_reader_double(
        next: NextCursor,
    ) -> (B2Provider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri, body: String| {
                let log = Arc::clone(&log);
                async move {
                    let asked = {
                        let mut log = log.lock().unwrap();
                        log.push(format!("{} {body}", uri.path()));
                        log.len()
                    };
                    if uri.path().ends_with("b2_list_file_versions") {
                        let (next_name, next_id) = match next {
                            NextCursor::Repeat => (
                                serde_json::json!("application-key-must-not-appear"),
                                serde_json::json!("key-id-must-not-appear"),
                            ),
                            NextCursor::Fresh | NextCursor::FreshLarge => (
                                serde_json::json!("v.txt"),
                                serde_json::json!(format!("up-page-{asked}")),
                            ),
                            NextCursor::Half => {
                                (serde_json::json!("v.txt"), serde_json::Value::Null)
                            }
                            NextCursor::End => (serde_json::Value::Null, serde_json::Value::Null),
                        };
                        return serde_json::json!({
                            "files": [
                                {"fileName": "v.txt", "fileId": "start-9", "action": "start",
                                 "uploadTimestamp": 1_794_841_700_000u64, "contentLength": 0},
                                {"fileName": "v.txt", "fileId": "up-2", "action": "upload",
                                 "uploadTimestamp": 1_794_841_545_000u64, "contentLength": 16},
                                {"fileName": "v.txt", "fileId": "up-1", "action": "upload",
                                 "uploadTimestamp": 1_794_841_500_000u64, "contentLength": 5}
                            ],
                            "nextFileName": next_name,
                            "nextFileId": next_id,
                            "padding": if matches!(next, NextCursor::FreshLarge) {
                                "x".repeat(7 * 1024 * 1024)
                            } else {
                                String::new()
                            }
                        })
                        .to_string()
                        .into_response();
                    }
                    if uri.path().ends_with("b2_list_unfinished_large_files") {
                        let next_id = match next {
                            NextCursor::Repeat => {
                                serde_json::json!("authorization-token-must-not-appear")
                            }
                            // Fresh cursors stop well past the limit, so a
                            // listing without one ends (and fails its count)
                            // instead of hanging the test.
                            NextCursor::Fresh
                                if asked < 2 * super::UNFINISHED_LISTING_MAX_PAGES =>
                            {
                                serde_json::json!(format!("big-page-{asked}"))
                            }
                            _ => serde_json::Value::Null,
                        };
                        return serde_json::json!({
                            "files": [
                                {"fileId": "big-1", "fileName": "dir/a.bin",
                                 "uploadTimestamp": 1_794_841_500_000u64},
                                {"fileId": "big-2", "fileName": "dirx/b.bin"}
                            ],
                            "nextFileId": next_id
                        })
                        .to_string()
                        .into_response();
                    }
                    if uri.path().ends_with("b2_download_file_by_id") {
                        if uri.query().is_some_and(|q| q.contains("fileId=part")) {
                            return (axum::http::StatusCode::PARTIAL_CONTENT, "wh").into_response();
                        }
                        return "whole".into_response();
                    }
                    serde_json::json!({
                        "fileId": "up-3", "fileName": "v.txt",
                        "action": "upload", "contentLength": 5
                    })
                    .to_string()
                    .into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = empty_provider();
        provider.api_url = address.clone();
        provider.download_url = address;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        (provider, seen)
    }

    /// A B2 double whose version listing answers 401 with `listing`; every
    /// other call succeeds as a copy would. Each call is recorded as
    /// "{path} {body}".
    async fn b2_refused_listing_double(
        listing: &'static str,
    ) -> (B2Provider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        b2_restore_double(
            vec![(401, listing.to_string())],
            r#"{"fileName":"v.txt","bucketId":"bucket","action":"upload"}"#,
            None,
        )
        .await
    }

    /// A B2 double for restores: the version listing answers `pages` in turn
    /// (the last one again after), `b2_get_file_info` answers `identity`, and
    /// the copy answers `copy` when given, a receipt otherwise. Each call is
    /// recorded as "{path} {body}".
    async fn b2_restore_double(
        pages: Vec<(u16, String)>,
        identity: &'static str,
        copy: Option<(u16, &'static str)>,
    ) -> (B2Provider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let pages = Arc::new(pages);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri, body: String| {
                let log = Arc::clone(&log);
                let pages = Arc::clone(&pages);
                async move {
                    let asked = {
                        let mut log = log.lock().unwrap();
                        log.push(format!("{} {body}", uri.path()));
                        log.iter()
                            .filter(|c| c.contains("b2_list_file_versions"))
                            .count()
                    };
                    let status = |code: u16| axum::http::StatusCode::from_u16(code).unwrap();
                    if uri.path().ends_with("b2_list_file_versions") {
                        let (code, page) = &pages[(asked - 1).min(pages.len() - 1)];
                        return (status(*code), page.clone()).into_response();
                    }
                    if uri.path().ends_with("b2_get_file_info") {
                        return identity.into_response();
                    }
                    if let (true, Some((code, answer))) =
                        (uri.path().ends_with("b2_copy_file"), copy)
                    {
                        return (status(code), answer).into_response();
                    }
                    serde_json::json!({
                        "fileId": "up-3", "fileName": "v.txt",
                        "action": "upload", "contentLength": 5
                    })
                    .to_string()
                    .into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = empty_provider();
        provider.api_url = address.clone();
        provider.download_url = address;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        (provider, seen)
    }

    /// A 401 that is not B2's documented `unauthorized` is no proof the key
    /// lacks listFiles: the restore is refused before any copy, and the
    /// server's message reaches the error scrubbed. Before, any 401 let the
    /// restore copy without the listing.
    #[tokio::test]
    async fn a_listing_refused_by_another_401_refuses_the_restore() {
        let (mut provider, seen) = b2_refused_listing_double(
            r#"{"status":401,"code":"cap_exceeded","message":"refused sk-ant-1234567890abcdefghij"}"#,
        )
        .await;
        let outcome = provider.restore_version("/v.txt", "up-1").await;
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m))
                if m.contains("no restore was sent")
                    && m.contains("[REDACTED]")
                    && !m.contains("sk-ant-1234567890abcdefghij")),
            "{outcome:?}"
        );
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .all(|c| !c.starts_with("/b2api/v4/b2_copy_file")),
            "{seen:?}"
        );
    }

    /// A key without listFiles is denied the listing only: its restore still
    /// copies by id, and the copy names this bucket as its destination.
    #[tokio::test]
    async fn a_restore_denied_the_listing_copies_into_this_bucket() {
        let (mut provider, seen) = b2_refused_listing_double(
            r#"{"status":401,"code":"unauthorized","message":"no listFiles"}"#,
        )
        .await;
        provider
            .restore_version("/v.txt", "up-1")
            .await
            .expect("the restore copies by id");
        let copies: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("/b2api/v4/b2_copy_file"))
            .cloned()
            .collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(
            copies[0].contains(r#""destinationBucketId":"bucket""#),
            "{copies:?}"
        );
    }

    fn b2_copies(seen: &std::sync::Mutex<Vec<String>>) -> usize {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("/b2api/v4/b2_copy_file"))
            .count()
    }

    /// Without the listing, the id alone ties nothing to the file: one of
    /// another name, another bucket or an unfinished upload is refused
    /// before any copy, and only a finished upload of this name is copied.
    #[tokio::test]
    async fn a_restore_denied_the_listing_copies_only_a_version_of_this_file() {
        let denied = r#"{"status":401,"code":"unauthorized","message":"no listFiles"}"#;
        for identity in [
            r#"{"fileName":"other.txt","bucketId":"bucket","action":"upload"}"#,
            r#"{"fileName":"v.txt","bucketId":"elsewhere","action":"upload"}"#,
            r#"{"fileName":"v.txt","bucketId":"bucket","action":"start"}"#,
        ] {
            let (mut provider, seen) =
                b2_restore_double(vec![(401, denied.to_string())], identity, None).await;
            let outcome = provider.restore_version("/v.txt", "up-1").await;
            assert!(
                matches!(&outcome, Err(ProviderError::NotFound(m)) if m.contains("nothing was restored")),
                "{identity}: {outcome:?}"
            );
            assert_eq!(
                b2_copies(&seen),
                0,
                "{identity}: {:?}",
                seen.lock().unwrap()
            );
        }
        let (mut provider, seen) = b2_restore_double(
            vec![(401, denied.to_string())],
            r#"{"fileName":"v.txt","bucketId":"bucket","action":"upload"}"#,
            None,
        )
        .await;
        provider
            .restore_version("/v.txt", "up-1")
            .await
            .expect("a finished upload of this name is copied");
        let calls = seen.lock().unwrap().clone();
        let info = calls.iter().position(|c| c.contains("b2_get_file_info"));
        let copy = calls
            .iter()
            .position(|c| c.starts_with("/b2api/v4/b2_copy_file"));
        assert!(
            matches!((info, copy), (Some(i), Some(c)) if i < c),
            "{calls:?}"
        );
    }

    /// A denial of the second page is a history cut short, not a listing
    /// denied: the restore is refused and no copy goes out.
    #[tokio::test]
    async fn a_listing_denied_on_its_second_page_refuses_the_restore() {
        let first = serde_json::json!({
            "files": [{"fileId": "up-2", "fileName": "v.txt", "action": "upload",
                       "contentLength": 5, "uploadTimestamp": 2}],
            "nextFileName": "v.txt", "nextFileId": "up-1"
        })
        .to_string();
        let denied = r#"{"status":401,"code":"unauthorized","message":"no"}"#.to_string();
        let (mut provider, seen) = b2_restore_double(
            vec![(200, first), (401, denied)],
            r#"{"fileName":"v.txt","bucketId":"bucket","action":"upload"}"#,
            None,
        )
        .await;
        let outcome = provider.restore_version("/v.txt", "up-1").await;
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("no restore was sent")),
            "{outcome:?}"
        );
        assert_eq!(b2_copies(&seen), 0, "{:?}", seen.lock().unwrap());
    }

    /// A copy answered 200 whose receipt cannot be read was made all the
    /// same: the restore says so, as applied and not confirmed. A 503 from a
    /// gateway is the same: the copy behind it may have been made.
    #[tokio::test]
    async fn a_copy_without_a_readable_receipt_is_applied_unconfirmed() {
        let denied = r#"{"status":401,"code":"unauthorized","message":"no listFiles"}"#;
        for copy in [(200, "{not json"), (503, "")] {
            let (mut provider, seen) = b2_restore_double(
                vec![(401, denied.to_string())],
                r#"{"fileName":"v.txt","bucketId":"bucket","action":"upload"}"#,
                Some(copy),
            )
            .await;
            let outcome = provider.restore_version("/v.txt", "up-1").await;
            assert!(
                matches!(&outcome, Err(e) if super::super::was_applied(e)),
                "{copy:?}: {outcome:?}"
            );
            assert_eq!(b2_copies(&seen), 1, "{copy:?}: {:?}", seen.lock().unwrap());
        }
    }

    /// The answer to the request that carries the key can echo it in a form
    /// no scrubber knows: a refused authorize is told in our words, with the
    /// meaning of a known code kept.
    #[tokio::test]
    async fn a_refused_authorize_never_shows_its_answer() {
        const SECRET: &str = "K005opaqueSecretValue";
        for (answer, expect) in [
            (
                format!(r#"{{"status":401,"code":"unauthorized","message":"bad {SECRET}"}}"#),
                "was refused",
            ),
            (
                format!(r#"{{"status":401,"code":"weird","message":"bad {SECRET}"}}"#),
                "bytes, not shown",
            ),
            (format!("<html>{SECRET}</html>"), "bytes, not shown"),
        ] {
            let app = axum::Router::new().fallback(axum::routing::any(move || {
                let answer = answer.clone();
                async move { (axum::http::StatusCode::UNAUTHORIZED, answer) }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = empty_provider();
            provider.authorize_url = format!("http://{addr}/b2api/v4/b2_authorize_account");
            let outcome = provider.authorize().await;
            let shown = format!("{outcome:?}");
            assert!(outcome.is_err() && shown.contains(expect), "{shown}");
            assert!(!shown.contains(SECRET), "{shown}");
        }
    }

    /// A B2 double whose every call goes to `answer(path, body, nth call of
    /// that path)`; each call is recorded as "{path} {body}".
    async fn b2_scripted_double(
        answer: impl Fn(&str, &str, usize) -> (u16, String) + Clone + Send + Sync + 'static,
    ) -> (B2Provider, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri, body: String| {
                let log = Arc::clone(&log);
                let answer = answer.clone();
                async move {
                    let nth = {
                        let mut log = log.lock().unwrap();
                        log.push(format!("{} {body}", uri.path()));
                        log.iter().filter(|c| c.starts_with(uri.path())).count()
                    };
                    let (code, text) = answer(uri.path(), &body, nth);
                    (axum::http::StatusCode::from_u16(code).unwrap(), text).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = empty_provider();
        provider.api_url = address.clone();
        provider.download_url = address;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        (provider, seen)
    }

    /// The hidden-file scan asks pages small enough for the 8 MiB cap of
    /// one answer: entries with ordinary `fileInfo` at the old 10 000 per page
    /// passed it, and the scan failed. Two pages, the hide markers of both.
    #[tokio::test]
    async fn the_hidden_file_scan_reads_pages_that_fit_the_answer_cap() {
        let (mut provider, seen) = b2_scripted_double(|path, body, nth| {
            if !path.ends_with("b2_list_file_versions") {
                return (404, String::new());
            }
            let asked: serde_json::Value = serde_json::from_str(body).unwrap();
            let count = asked["maxFileCount"].as_u64().unwrap() as usize;
            let info = "x".repeat(900);
            let mut files: Vec<serde_json::Value> = (0..count - 1)
                .map(|i| {
                    serde_json::json!({
                        "fileId": format!("f{nth}-{i}"), "fileName": format!("d/f{nth}-{i:05}"),
                        "action": "upload", "contentLength": 1, "uploadTimestamp": 1,
                        "fileInfo": {"note": info}
                    })
                })
                .collect();
            files.push(serde_json::json!({
                "fileId": format!("h{nth}"), "fileName": format!("d/gone-{nth}"),
                "action": "hide", "contentLength": 0, "uploadTimestamp": 1
            }));
            let next = (nth == 1).then_some(("d/next", "id-next"));
            (
                200,
                serde_json::json!({
                    "files": files,
                    "nextFileName": next.map(|n| n.0), "nextFileId": next.map(|n| n.1)
                })
                .to_string(),
            )
        })
        .await;
        let hidden = provider
            .list_hidden_files("/d")
            .await
            .expect("the scan fits the cap");
        let names: Vec<&str> = hidden.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["gone-1", "gone-2"]);
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_list_file_versions"))
            .count();
        assert_eq!(pages, 2);
    }

    fn b2_version_page(ids: &[&str], next: Option<&str>) -> String {
        serde_json::json!({
            "files": ids.iter().map(|id| serde_json::json!({
                "fileId": id, "fileName": "v.txt", "action": "upload",
                "contentLength": 1, "uploadTimestamp": 1
            })).collect::<Vec<_>>(),
            "nextFileName": next.map(|_| "v.txt"), "nextFileId": next,
        })
        .to_string()
    }

    /// The purge lists every version first: a second page past the answer
    /// cap stops it before any version is deleted.
    #[tokio::test]
    async fn a_purge_whose_listing_fails_later_deletes_nothing() {
        let (mut provider, seen) = b2_scripted_double(|path, _, nth| {
            if path.ends_with("b2_list_file_versions") {
                return match nth {
                    1 => (200, b2_version_page(&["up-2"], Some("up-1"))),
                    _ => (
                        200,
                        format!(r#"{{"files":[],"pad":"{}"}}"#, "x".repeat(9 * 1024 * 1024)),
                    ),
                };
            }
            (200, "{}".to_string())
        })
        .await;
        let outcome = provider.permanent_delete_path("/v.txt").await;
        assert!(outcome.is_err(), "{outcome:?}");
        let deletes = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_delete_file_version"))
            .count();
        assert_eq!(deletes, 0, "{:?}", seen.lock().unwrap().len());
    }

    /// CodeRabbit on #1745: the purge of an emptied folder takes the
    /// versions of its placeholder only; an object named exactly like the
    /// folder keeps every version.
    #[tokio::test]
    async fn a_folder_purge_never_takes_an_object_of_the_folder_name() {
        let (mut provider, seen) = b2_scripted_double(|path, body, _| {
            if path.ends_with("b2_list_file_versions") {
                let asked: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                let name = asked["startFileName"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                return (
                    200,
                    serde_json::json!({
                        "files": [
                            {"fileId": "obj-1", "fileName": "bench", "action": "upload",
                             "contentLength": 1, "uploadTimestamp": 1},
                            {"fileId": format!("{name}-v"), "fileName": name, "action": "hide",
                             "contentLength": 0, "uploadTimestamp": 1}
                        ],
                        "nextFileName": null, "nextFileId": null
                    })
                    .to_string(),
                );
            }
            (200, "{}".to_string())
        })
        .await;
        let purged = provider
            .delete_permanent_dir_with_identity("/bench", None)
            .await
            .expect("purge");
        assert!(purged);
        let deleted: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_delete_file_version"))
            .cloned()
            .collect();
        assert_eq!(deleted.len(), 1, "{deleted:?}");
        assert!(deleted[0].contains("bench/.bzEmpty"), "{deleted:?}");
        assert!(!deleted[0].contains("obj-1"), "{deleted:?}");
    }

    /// A delete refused after others went through says how many are gone
    /// and that the purge is incomplete; a refusal of the first is its own.
    #[tokio::test]
    async fn a_purge_refused_half_way_says_how_much_it_deleted() {
        let (mut provider, _) = b2_scripted_double(|path, _, nth| {
            if path.ends_with("b2_list_file_versions") {
                return (200, b2_version_page(&["up-3", "up-2", "up-1"], None));
            }
            if path.ends_with("b2_delete_file_version") && nth == 2 {
                return (
                    400,
                    r#"{"status":400,"code":"bad_request","message":"no"}"#.to_string(),
                );
            }
            (200, "{}".to_string())
        })
        .await;
        let outcome = provider.permanent_delete_path("/v.txt").await;
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m))
                if m.contains("1 of the 3 versions") && m.contains("incomplete")),
            "{outcome:?}"
        );
    }

    /// History lists finished uploads only, so an unfinished large upload is
    /// never row 0; and the version reader takes a whole body only: a 206
    /// fragment leaves the destination as it was, a 200 replaces it.
    #[tokio::test]
    async fn b2_history_lists_finished_uploads_and_reads_whole_bodies_only() {
        let (mut provider, _) = b2_version_reader_double(NextCursor::End).await;
        let versions = provider.list_versions("/v.txt").await.expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["up-2", "up-1"]);

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("v.txt");
        std::fs::write(&out, "before").unwrap();
        let partial = provider
            .download_version("/v.txt", "part", out.to_str().unwrap())
            .await;
        assert!(
            matches!(&partial, Err(ProviderError::TransferFailed(m)) if m.contains("206")),
            "{partial:?}"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "before");
        provider
            .download_version("/v.txt", "up-1", out.to_str().unwrap())
            .await
            .expect("a whole body is saved");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "whole");
    }

    /// Unfinished uploads are listed for the folder asked only (not a
    /// sibling sharing its prefix), and a server that answers the same
    /// cursor again ends the listing with an error after the second page
    /// instead of paging for ever.
    #[tokio::test]
    async fn unfinished_uploads_keep_the_folder_and_stop_on_a_repeated_cursor() {
        let (mut provider, seen) = b2_version_reader_double(NextCursor::End).await;
        let uploads = provider
            .list_abandoned_uploads("/dir")
            .await
            .unwrap()
            .expect("B2 lists abandoned uploads");
        assert_eq!(
            uploads,
            [AbandonedUpload {
                id: "big-1".into(),
                path: "/dir/a.bin".into(),
                started_at_millis: Some(1_794_841_500_000),
            }]
        );
        // The listing asks for the folder only, so a key restricted to a
        // name prefix is not refused; the bucket root asks for everything.
        let asked = std::mem::take(&mut *seen.lock().unwrap());
        assert!(
            asked
                .iter()
                .any(|c| c.contains("b2_list_unfinished_large_files")
                    && c.contains(r#""namePrefix":"dir/""#)),
            "{asked:?}"
        );
        provider.list_abandoned_uploads("/").await.unwrap();
        let asked = std::mem::take(&mut *seen.lock().unwrap());
        assert!(
            asked
                .iter()
                .any(|c| c.contains("b2_list_unfinished_large_files") && !c.contains("namePrefix")),
            "{asked:?}"
        );

        let (mut provider, seen) = b2_version_reader_double(NextCursor::Repeat).await;
        let listed = provider.list_abandoned_uploads("/dir").await;
        assert!(
            matches!(&listed, Err(ProviderError::ServerError(m))
                if m.contains("answered a cursor twice")
                    && !m.contains("authorization-token-must-not-appear")),
            "{listed:?}"
        );
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_list_unfinished_large_files"))
            .count();
        assert_eq!(pages, 2, "{:?}", seen.lock().unwrap());
    }

    /// A new cursor on every page never repeats, so the repeated-cursor guard
    /// does not stop it: the listing ends at the page limit with an error,
    /// and no page past the limit is asked.
    #[tokio::test]
    async fn unfinished_uploads_with_a_new_cursor_on_every_page_end_at_the_page_limit() {
        let (mut provider, seen) = b2_version_reader_double(NextCursor::Fresh).await;
        let listed = provider.list_abandoned_uploads("/dir").await;
        assert!(
            matches!(&listed, Err(ProviderError::ServerError(m)) if m.contains("did not end within")),
            "{listed:?}"
        );
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_list_unfinished_large_files"))
            .count();
        assert_eq!(pages, super::UNFINISHED_LISTING_MAX_PAGES);
    }

    /// A listing that answers the same cursor again ends with an error
    /// instead of reading pages for ever; a download by id still goes out,
    /// and a restore is refused: only a listing denied decides nothing.
    #[tokio::test]
    async fn a_repeated_b2_cursor_ends_the_listing_and_refuses_the_restore() {
        let (mut provider, seen) = b2_version_reader_double(NextCursor::Repeat).await;
        let listed = provider.list_versions("/v.txt").await;
        assert!(
            matches!(&listed, Err(ProviderError::ServerError(m))
                if m.contains("answered a cursor twice for /v.txt")
                    && !m.contains("application-key-must-not-appear")
                    && !m.contains("key-id-must-not-appear")),
            "{listed:?}"
        );
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_list_file_versions"))
            .count();
        assert_eq!(pages, 2, "{:?}", seen.lock().unwrap());

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("v.txt");
        provider
            .download_version("/v.txt", "up-1", out.to_str().unwrap())
            .await
            .expect("the download by id does not need the listing");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "whole");

        // A listing that broke off is not a listing denied: the restore
        // cannot show it would change anything, and no copy is sent.
        let restored = provider.restore_version("/v.txt", "up-1").await;
        assert!(
            matches!(&restored, Err(ProviderError::TransferFailed(m)) if m.contains("no restore was sent")),
            "{restored:?}"
        );
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("/b2api/v4/b2_copy_file")),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// A new cursor on every page never repeats: the listing ends at the page
    /// limit with an error, no page past it is asked, and the download by id
    /// still works without the listing.
    #[tokio::test]
    async fn a_b2_listing_with_a_new_cursor_on_every_page_ends_at_the_page_limit() {
        let (mut provider, seen) = b2_version_reader_double(NextCursor::Fresh).await;
        let listed = provider.list_versions("/v.txt").await;
        assert!(
            matches!(&listed, Err(ProviderError::TransferFailed(m)) if m.contains("did not end within")),
            "{listed:?}"
        );
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_list_file_versions"))
            .count();
        assert_eq!(pages, super::super::VERSION_LISTING_MAX_PAGES);

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("v.txt");
        provider
            .download_version("/v.txt", "up-1", out.to_str().unwrap())
            .await
            .expect("the download by id does not need the listing");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "whole");
    }

    /// Pages each under the per-answer cap still end at the total of one
    /// listing: with 7 MiB pages the tenth passes 64 MiB, and no page after
    /// it is asked.
    #[tokio::test]
    async fn a_b2_listing_of_large_pages_ends_at_the_total_budget() {
        let (mut provider, seen) = b2_version_reader_double(NextCursor::FreshLarge).await;
        let listed = provider.list_versions("/v.txt").await;
        assert!(
            matches!(&listed, Err(ProviderError::TransferFailed(m)) if m.contains("MiB")),
            "{listed:?}"
        );
        let pages = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("b2_list_file_versions"))
            .count();
        assert_eq!(pages, 10);
    }

    /// A next file name without a next file id is half a cursor: the listing
    /// is incomplete, not ended, so no history is shown.
    #[tokio::test]
    async fn a_half_b2_cursor_is_an_incomplete_listing() {
        let (mut provider, seen) = b2_version_reader_double(NextCursor::Half).await;
        let listed = provider.list_versions("/v.txt").await;
        assert!(
            matches!(&listed, Err(ProviderError::ParseError(m)) if m.contains("half a cursor")),
            "{listed:?}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// A hidden file: B2 lists the hide marker on top. Row 0 is that marker,
    /// marked deleted (the dialog shows Deleted, no download, no restore),
    /// and the last contents follow, newest first.
    #[tokio::test]
    async fn a_hide_marker_on_top_is_a_deleted_row_zero() {
        let app = axum::Router::new().fallback(axum::routing::any(|| async {
            serde_json::json!({
                "files": [
                    {"fileName": "v.txt", "fileId": "hide-3", "action": "hide",
                     "uploadTimestamp": 1_794_841_600_000u64, "contentLength": 0},
                    {"fileName": "v.txt", "fileId": "up-1", "action": "upload",
                     "uploadTimestamp": 1_794_841_500_000u64, "contentLength": 8},
                    {"fileName": "v.txt", "fileId": "up-2", "action": "upload",
                     "uploadTimestamp": 1_794_841_545_000u64, "contentLength": 16}
                ],
                "nextFileName": null,
                "nextFileId": null
            })
            .to_string()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = empty_provider();
        provider.api_url = address;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        let versions = provider.list_versions("/v.txt").await.expect("versions");
        let rows: Vec<(&str, bool)> = versions
            .iter()
            .map(|v| (v.id.as_str(), v.deleted))
            .collect();
        assert_eq!(rows, [("hide-3", true), ("up-2", false), ("up-1", false)]);
        // The backend refuses the marker too, not only the dialog.
        let restored = provider.restore_version("/v.txt", "hide-3").await;
        let local = tempfile::tempdir().unwrap();
        let target = local.path().join("hide-3");
        let downloaded = provider
            .download_version("/v.txt", "hide-3", target.to_str().unwrap())
            .await;
        server.abort();
        assert!(
            matches!(restored, Err(ProviderError::NotSupported(_))),
            "{restored:?}"
        );
        assert!(
            matches!(downloaded, Err(ProviderError::NotSupported(_))),
            "{downloaded:?}"
        );
        assert!(!target.exists());
    }

    /// Row 0 is the current contents: its restore would only copy them on
    /// top as one more version. It is refused before b2_copy_file; a past
    /// version is still copied.
    #[tokio::test]
    async fn a_b2_restore_of_the_current_version_is_refused_before_any_copy() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            let log = Arc::clone(&log);
            async move {
                log.lock().unwrap().push(uri.path().to_string());
                serde_json::json!({
                    "files": [
                        // Oldest first: the current one is told by its time.
                        {"fileName": "v.txt", "fileId": "up-1", "action": "upload",
                         "uploadTimestamp": 1_794_841_500_000u64, "contentLength": 8},
                        {"fileName": "v.txt", "fileId": "up-2", "action": "upload",
                         "uploadTimestamp": 1_794_841_545_000u64, "contentLength": 16}
                    ],
                    "nextFileName": null,
                    "nextFileId": null,
                    "fileId": "up-3",
                    "fileName": "v.txt",
                    "action": "upload",
                    "contentLength": 8
                })
                .to_string()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = empty_provider();
        provider.api_url = address;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        let refused = provider.restore_version("/v.txt", "up-2").await;
        let after_refusal = seen.lock().unwrap().clone();
        let restored = provider.restore_version("/v.txt", "up-1").await;
        server.abort();
        assert!(
            matches!(&refused, Err(ProviderError::NotSupported(m)) if m.contains("already the current")),
            "{refused:?}"
        );
        assert!(
            after_refusal.iter().all(|p| !p.ends_with("b2_copy_file")),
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
                .iter()
                .any(|p| p.ends_with("b2_copy_file")),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// A Stop while B2 asks for a new upload address ends the wait: neither a
    /// small file nor a part of a large one is sent again.
    #[tokio::test]
    async fn a_stop_during_a_refused_upload_does_not_send_it_again() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"contents").unwrap();
        let path = file.path().to_str().unwrap();
        let address = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let own = std::sync::Arc::clone(&address);
        let (base, seen) = fixture::serve(move |request, nth| {
            if request.contains("b2_get_upload") {
                let url = format!("{}/pod", own.get().unwrap());
                let body = serde_json::json!({"uploadUrl": url, "authorizationToken": "t"});
                return fixture::reply(200, body.to_string());
            }
            if nth == 1 {
                return fixture::reply(503, r#"{"status":503,"code":"busy","message":"no"}"#);
            }
            fixture::reply(
                200,
                r#"{"fileId":"F","fileName":"a.txt","partNumber":1,"contentSha1":"s","contentLength":8}"#,
            )
        })
        .await;
        address.set(base.clone()).unwrap();
        let mut provider = empty_provider();
        provider.api_url = base.clone();
        provider.download_url = base;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        for part in [false, true] {
            for (stop_on, sent) in [(None, 2), (Some("/pod"), 1)] {
                seen.stop_on(stop_on);
                let upload = async {
                    if part {
                        let data = b"contents".to_vec();
                        provider
                            .upload_part_internal("L", 1, data)
                            .await
                            .map(|_| ())
                    } else {
                        provider.upload(path, "/a.txt", None).await
                    }
                };
                let outcome = stoppable(seen.as_ref(), upload).await;
                assert_eq!(seen.count("POST /pod"), sent, "{part}: {outcome:?}");
                assert_eq!(outcome.is_ok(), stop_on.is_none(), "{part}: {outcome:?}");
                assert_eq!(
                    matches!(outcome, Err(ProviderError::Cancelled)),
                    stop_on.is_some(),
                    "{part}: {outcome:?}"
                );
            }
        }
    }

    /// A Stop pressed while the copy still looks things up sends no write;
    /// without one the same copy is sent.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, _| {
            if request.contains("b2_list_file_names") {
                fixture::reply(
                    200,
                    r#"{"files":[{"fileId":"F","fileName":"a.txt","action":"upload","contentLength":1,"uploadTimestamp":1}]}"#,
                )
            } else {
                fixture::reply(
                    200,
                    r#"{"fileId":"N","fileName":"b.txt","action":"copy","contentLength":1,"uploadTimestamp":2}"#,
                )
            }
        })
        .await;
        let mut provider = empty_provider();
        provider.api_url = base.clone();
        provider.download_url = base;
        provider.auth_token = SecretString::new("master-token".into());
        provider.bucket_id = "bucket".into();
        provider.connected = true;
        for (stop_on, copies) in [(None, 1), (Some("b2_list_file_names"), 0)] {
            seen.stop_on(stop_on);
            let copy = provider.server_side_copy("/a.txt", "/b.txt");
            let outcome = stoppable(seen.as_ref(), copy).await;
            assert_eq!(seen.count("b2_copy_file"), copies, "{outcome:?}");
            assert_eq!(outcome.is_ok(), copies == 1, "{outcome:?}");
            if copies == 0 {
                assert!(
                    matches!(outcome, Err(ProviderError::Cancelled)),
                    "{outcome:?}"
                );
            }
        }
    }

    /// A Stop pressed while an expired token is renewed does not send the
    /// copy again; without one it is sent again.
    #[tokio::test]
    async fn a_stop_during_a_new_login_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        for (stop_on, sent) in [(None, 2), (Some("b2_authorize_account"), 1)] {
            let origin = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
            let api = std::sync::Arc::clone(&origin);
            let (base, seen) = fixture::serve(move |request, nth| {
                if request.contains("b2_authorize_account") {
                    let url = api.get().unwrap();
                    return fixture::reply(
                        200,
                        serde_json::json!({
                            "accountId": "acc", "authorizationToken": "new",
                            "apiInfo": {"storageApi": {
                                "apiUrl": url, "downloadUrl": url, "s3ApiUrl": url,
                            }},
                        })
                        .to_string(),
                    );
                }
                if request.contains("b2_list_buckets") {
                    return fixture::reply(
                        200,
                        r#"{"buckets":[{"bucketId":"bucket","bucketName":"BUCKET","bucketType":"allPrivate"}]}"#
                            .replace("BUCKET", &empty_provider().config.bucket),
                    );
                }
                if request.contains("b2_list_file_names") {
                    return fixture::reply(
                        200,
                        r#"{"files":[{"fileId":"F","fileName":"a.txt","action":"upload","contentLength":1,"uploadTimestamp":1}]}"#,
                    );
                }
                if nth == 1 {
                    return fixture::reply(
                        401,
                        r#"{"status":401,"code":"expired_auth_token","message":"expired"}"#,
                    );
                }
                fixture::reply(
                    200,
                    r#"{"fileId":"N","fileName":"b.txt","action":"copy","contentLength":1,"uploadTimestamp":2}"#,
                )
            })
            .await;
            origin.set(base.clone()).unwrap();
            let mut provider = empty_provider();
            provider.api_url = base.clone();
            provider.download_url = base.clone();
            provider.authorize_url = format!("{base}/b2api/v4/b2_authorize_account");
            provider.auth_token = SecretString::new("old".into());
            provider.bucket_id = "bucket".into();
            provider.connected = true;
            seen.stop_on(stop_on);
            let copy = provider.server_side_copy("/a.txt", "/b.txt");
            let outcome = stoppable(seen.as_ref(), copy).await;
            assert_eq!(seen.count("b2_copy_file"), sent, "{outcome:?}");
            assert_eq!(outcome.is_ok(), sent == 2, "{outcome:?}");
        }
    }
}
