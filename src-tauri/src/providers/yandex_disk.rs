//! Yandex Disk Storage Provider
//!
//! Implements StorageProvider for Yandex Disk using the REST API v1.
//! Authentication: OAuth 2.0 token (long-lived, 1 year).
//! API: https://cloud-api.yandex.net/v1/disk
//!
//! Key characteristics:
//! - JSON responses (not XML)
//! - Two-step upload/download (get URL -> transfer)
//! - Path-based API with `disk:/` prefix
//! - Auth header: `Authorization: OAuth {token}` (not Bearer)
//! - 5 GB free storage

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use reqwest::header::{HeaderValue, AUTHORIZATION};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::{
    response_bytes_with_limit, sanitize_api_error, MultipartHandle, ProviderError, ProviderType,
    RemoteEntry, ShareLinkCapabilities, ShareLinkInfo, ShareLinkOptions, ShareLinkResult,
    StorageInfo, StorageProvider, UploadedPart, MAX_DOWNLOAD_TO_BYTES,
};

const API_BASE: &str = "https://cloud-api.yandex.net/v1/disk";

/// Budget for polling a queued `/resources` operation (move, copy, delete,
/// trash). These finish server-side in seconds; a longer wait means the
/// operation is stuck, not slow.
const YANDEX_OPERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a copy is followed once the provider was given back: nothing
/// waits for it but the copy itself.
const YANDEX_COPY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
/// How long the body of an accepted copy may take: it names the operation in a
/// few bytes, and no Stop is seen while it is read.
const YANDEX_COPY_ANSWER_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    std::time::Duration::from_secs(60)
};
/// Failed status reads in a row after which a copy is no longer followed.
const YANDEX_COPY_FAILED_READS: u32 = 5;

/// Budget for upload-by-url, where the queued operation is Yandex fetching a
/// third-party URL. Sized for a real download, not for an API round trip.
const YANDEX_REMOTE_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

/// Maximum number of attempts (initial + retries) for an upload PUT against
/// a Yandex upload-target URL. Each attempt re-acquires the upload-target
/// because the URL has a short TTL and may already be 410 Gone if reused.
const YANDEX_UPLOAD_MAX_ATTEMPTS: u32 = 3;

/// Base delay for exponential backoff between upload retries (500 ms, 1 s, 2 s).
const YANDEX_UPLOAD_BACKOFF_BASE_MS: u64 = 500;

/// Y3 fix: switch to chunked Content-Range upload for files larger than this
/// threshold. Yandex Disk caps upload throughput around 1 Mbps server-side and
/// closes the TCP connection mid-stream on long single-shot PUTs, so a 100 MiB
/// payload (~13 min) and a 1 GiB payload (~2 h) reliably fail under retries
/// that all rebuild the same single connection. Splitting the body lets each
/// PUT bound itself to a few seconds and survive Yandex's idle disconnects.
/// Below this threshold the original single-PUT path is preserved unchanged.
const YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB

/// Per-chunk size for the resumable PUT loop. 8 MiB sits comfortably within
/// the empirical 1 Mbps Yandex upload cap: each chunk completes in ~60 s
/// well below any plausible idle-timeout the server enforces.
const YANDEX_UPLOAD_CHUNK_SIZE_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum retries per chunk on transient 5xx/network errors before we
/// either re-acquire a fresh upload-target or surface the failure.
const YANDEX_UPLOAD_CHUNK_MAX_RETRIES: u32 = 4;

/// Maximum number of full upload-session restarts when the upload-target URL
/// returns 410 Gone (TTL expired) mid-transfer. A fresh session restarts the
/// payload from byte 0; we cap retries to bound worst-case wall time.
const YANDEX_UPLOAD_MAX_SESSION_RESTARTS: u32 = 2;

#[cfg(debug_assertions)]
fn yd_log(msg: &str) {
    eprintln!("[yandex-disk] {}", msg);
}

#[cfg(not(debug_assertions))]
fn yd_log(_msg: &str) {}

/// HTTP statuses that indicate a transient failure during upload PUT and
/// can be retried after re-acquiring a fresh upload-target.
fn is_yandex_upload_retryable_status(status: reqwest::StatusCode) -> bool {
    let code = status.as_u16();
    status.is_server_error() || code == 408 || code == 425 || code == 429
}

/// Whether Yandex turned the upload away before storing it. After a server
/// error the file may already be there.
fn yandex_upload_refused(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429)
}

/// Whether an attempt to send the chunk ending at `chunk_end` cannot have
/// stored the file: it was turned away, or bytes of the file still follow.
/// Measured on Yandex Disk on 2026-12-23: an upload over an existing file,
/// killed after three chunks of five, left that file as it was.
fn chunk_stored_nothing(refused: bool, chunk_end: u64, total: u64) -> bool {
    refused || chunk_end + 1 < total
}

/// How an upload ends when it is stopped before it is sent again: `Cancelled`
/// when no attempt can have stored the file, else what may be there.
fn stopped_upload(maybe_stored: Option<ProviderError>) -> ProviderError {
    match maybe_stored {
        None => ProviderError::Cancelled,
        Some(error) => ProviderError::PartialCopy(format!(
            "The upload was stopped after an attempt whose outcome is unknown ({error}): the file may already be at the destination, check it before copying again"
        )),
    }
}

/// Wait before a failed upload is sent again. An `error` after which the file
/// may have arrived is kept in `maybe_stored` for the rest of the upload: a
/// Stop then says so, also when a later attempt was refused.
async fn wait_to_repeat_upload(
    backoff_ms: u64,
    refused: bool,
    error: ProviderError,
    maybe_stored: &mut Option<ProviderError>,
) -> Result<(), ProviderError> {
    if !refused {
        *maybe_stored = Some(error);
    }
    let delay = std::time::Duration::from_millis(backoff_ms);
    if super::copy_stop::stopped_during(delay).await {
        return Err(stopped_upload(maybe_stored.take()));
    }
    Ok(())
}

/// ProviderError variants raised during the GET upload-target step that
/// indicate a transient failure worth retrying with backoff. A request the
/// server never answered is `Timeout` (it was a `NetworkError` before timeouts
/// were classified), and is as transient as a reset connection.
fn is_yandex_upload_retryable_error(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::NetworkError(_) | ProviderError::ServerError(_) | ProviderError::Timeout,
    )
}

// ─── API Response Structures ─────────────────────────────────────────

fn yandex_operation_url(href: &str) -> Result<reqwest::Url, ProviderError> {
    let url = reqwest::Url::parse(href)
        .map_err(|_| ProviderError::InvalidPath("Invalid Yandex operation URL".into()))?;
    if url.scheme() != "https"
        || url.host_str() != Some("cloud-api.yandex.net")
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || !url.path().starts_with("/v1/disk/operations/")
    {
        return Err(ProviderError::InvalidPath(
            "Refusing a Yandex operation URL outside the authenticated API".into(),
        ));
    }
    Ok(url)
}

fn yandex_operation_done(status: &str) -> Result<bool, ProviderError> {
    match status {
        "success" => Ok(true),
        "in-progress" => Ok(false),
        "failed" => Err(ProviderError::ServerError(
            "Yandex Disk operation failed".into(),
        )),
        _ => Err(ProviderError::ParseError(
            "Unknown Yandex Disk operation status".into(),
        )),
    }
}

#[derive(Debug, Deserialize)]
struct YdDiskInfo {
    #[serde(default)]
    user: Option<YdAccount>,
    #[serde(default)]
    total_space: u64,
    #[serde(default)]
    used_space: u64,
    #[serde(default)]
    trash_size: u64,
}

#[derive(Debug, Deserialize)]
struct YdAccount {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    login: String,
}

#[derive(Debug, Deserialize)]
struct YdResource {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default, rename = "type")]
    resource_type: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    modified: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    created: Option<String>,
    #[serde(default)]
    md5: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    public_url: Option<String>,
    #[serde(default)]
    origin_path: Option<String>,
    #[serde(default, rename = "_embedded")]
    embedded: Option<YdResourceList>,
}

#[derive(Debug, Deserialize)]
struct YdResourceList {
    #[serde(default)]
    items: Vec<YdResource>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    offset: u64,
    #[serde(default)]
    #[allow(dead_code)]
    limit: u64,
}

#[derive(Debug, Deserialize)]
struct YdLink {
    href: String,
    #[allow(dead_code)]
    method: Option<String>,
}

/// Side-band metadata embedded in `MultipartHandle.upload_id` for the
/// Yandex Disk chunked-upload path (S3-T05). `href` is the ephemeral
/// upload-target signed URL returned by `/v1/disk/resources/upload`;
/// `encoded_path` is the URL-encoded disk path the runner can re-use
/// to re-acquire a fresh target if the original expires (410 Gone).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct YandexMultipartMeta {
    href: String,
    encoded_path: String,
    total: u64,
    part: u64,
}

impl YandexMultipartMeta {
    fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    fn decode(raw: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(raw).map_err(|e| {
            ProviderError::Other(format!("Yandex Disk multipart handle decode failed: {}", e))
        })
    }
}

/// Compute the per-chunk size the runner should slice `total` bytes into.
///
/// Matches the legacy `YANDEX_UPLOAD_CHUNK_SIZE_BYTES` (8 MiB) so the
/// trait wiring and the legacy single-shot path agree on chunk geometry.
fn yandex_runner_part_size(total: u64) -> u64 {
    YANDEX_UPLOAD_CHUNK_SIZE_BYTES.min(total.max(1))
}

/// Validate that a Yandex API-returned URL is safe to follow (SSRF prevention).
fn validate_yd_url(url: &str) -> Result<(), ProviderError> {
    if !url.starts_with("https://") {
        return Err(ProviderError::ServerError(format!(
            "Unsafe URL scheme (expected https): {}",
            &url[..url.floor_char_boundary(40)]
        )));
    }
    if let Some(host) = url
        .strip_prefix("https://")
        .and_then(|s| s.split('/').next())
    {
        let host = host.split(':').next().unwrap_or(host);
        if !host.ends_with(".yandex.net")
            && !host.ends_with(".yandex.ru")
            && !host.ends_with(".yandex.com")
            && !host.ends_with(".yandexcloud.net")
        {
            return Err(ProviderError::ServerError(format!(
                "Unexpected host in Yandex URL: {}",
                host
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct YdError {
    #[serde(default)]
    error: String,
    #[serde(default)]
    description: String,
}

// ─── Path Helpers ────────────────────────────────────────────────────

/// Validate a path for traversal attacks and null bytes.
fn validate_yd_path(path: &str) -> Result<(), ProviderError> {
    if path.contains('\0') {
        return Err(ProviderError::InvalidPath(
            "Path contains null byte".to_string(),
        ));
    }
    for component in path.split('/') {
        if component == ".." {
            return Err(ProviderError::InvalidPath(
                "Path traversal (..) not allowed".to_string(),
            ));
        }
    }
    Ok(())
}

/// Encode a Yandex Disk path for use in query parameters.
/// Paths are prefixed with `disk:/` and each segment is URL-encoded individually.
fn encode_yd_path(path: &str) -> String {
    let clean = path.trim_start_matches("disk:");
    let clean = clean.trim_start_matches('/');
    if clean.is_empty() {
        return "disk:/".to_string();
    }
    let encoded_segments: Vec<String> = clean
        .split('/')
        .filter(|seg| !seg.is_empty())
        .map(|seg| urlencoding::encode(seg).into_owned())
        .collect();
    format!("disk:/{}", encoded_segments.join("/"))
}

/// Normalize a path from the API response (strip `disk:/` prefix) to internal format.
fn normalize_path(api_path: &str) -> String {
    let stripped = api_path.strip_prefix("disk:").unwrap_or(api_path);
    if stripped.is_empty() || stripped == "/" {
        "/".to_string()
    } else if stripped.starts_with('/') {
        stripped.to_string()
    } else {
        format!("/{}", stripped)
    }
}

/// Convert a YdResource to a RemoteEntry.
fn resource_to_entry(res: &YdResource) -> RemoteEntry {
    let norm_path = normalize_path(&res.path);
    let mut metadata = HashMap::new();
    if let Some(ref md5) = res.md5 {
        metadata.insert("md5".to_string(), md5.clone());
    }
    if let Some(ref url) = res.public_url {
        metadata.insert("public_url".to_string(), url.clone());
    }
    if let Some(ref origin) = res.origin_path {
        metadata.insert("origin_path".to_string(), origin.clone());
    }
    RemoteEntry {
        name: res.name.clone(),
        path: norm_path,
        is_dir: res.resource_type == "dir",
        size: res.size,
        modified: res.modified.clone(),
        permissions: None,
        owner: None,
        group: None,
        is_symlink: false,
        link_target: None,
        mime_type: res.mime_type.clone(),
        metadata,
    }
}

/// The user-facing sentence for an auth failure, which is NOT the same question
/// as whether the failure is terminal.
///
/// Both were answered by one predicate, so every terminal condition came out as
/// "token revoked or expired: regenerate the OAuth token". A SCOPE problem is
/// terminal, correctly, and it is not a dead token: telling its owner to
/// regenerate a token that is perfectly valid sends them to repair the one
/// thing that is not broken, and the real cause, a missing permission on the
/// application, is not mentioned at all.
///
/// The retry decision is unchanged and still asks
/// [`is_yandex_terminal_auth_message`]. Only the sentence splits.
fn yandex_auth_message(description: &str) -> String {
    let clean = if description.trim().is_empty() {
        "Unauthorized"
    } else {
        description.trim()
    };
    let lower = clean.to_ascii_lowercase();
    if lower.contains("scope") {
        return format!(
            "Yandex refused the token's permissions: {}. The token itself is valid; the application is missing a scope, so re-authorise it with Disk access rather than regenerating the token.",
            clean
        );
    }
    if is_yandex_terminal_auth_message(clean) {
        format!(
            "Yandex token revoked or expired: {}. Regenerate the OAuth token at oauth.yandex.com and re-add the server.",
            clean
        )
    } else {
        clean.to_string()
    }
}

fn is_yandex_terminal_auth_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    // Kept as text (#1506 row 164): Yandex sends only UnauthorizedError/401 for every token problem; the description is its own prose.
    lower.contains("revoked")
        || lower.contains("expired")
        || lower.contains("invalid_token")
        || lower.contains("invalid oauth")
        || lower.contains("token is invalid")
        || lower.contains("token not valid")
}

fn is_yandex_retryable_auth_error(err: &ProviderError) -> bool {
    match err {
        ProviderError::AuthenticationFailed(message) => !is_yandex_terminal_auth_message(message),
        _ => false,
    }
}

// ─── Provider ────────────────────────────────────────────────────────

pub struct YandexDiskProvider {
    client: reqwest::Client,
    resume_account: String,
    authenticated_account: Option<String>,
    authenticated_uid: Option<String>,
    authenticated_login: Option<String>,
    access_token: SecretString,
    connected: bool,
    current_path: String,
    /// The API base of a local double, in tests.
    #[cfg(test)]
    api_base_override: Option<String>,
}

impl YandexDiskProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(access_token: String, initial_path: Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(crate::providers::AEROFTP_USER_AGENT)
            .connect_timeout(crate::providers::http_limits::limit(
                std::time::Duration::from_secs(30),
            ))
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ))
            .build()
            .unwrap_or_default();
        Self {
            client,
            resume_account: uuid::Uuid::new_v4().to_string(),
            authenticated_account: None,
            authenticated_uid: None,
            authenticated_login: None,
            access_token: SecretString::from(access_token),
            connected: false,
            current_path: initial_path.unwrap_or_else(|| "/".to_string()),
            #[cfg(test)]
            api_base_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_api_base(mut self, base: &str) -> Self {
        self.api_base_override = Some(base.into());
        self
    }

    /// `API_BASE`, pointed at a local double in tests.
    fn api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.api_base_override {
            return base;
        }
        API_BASE
    }

    fn auth_header(&self) -> HeaderValue {
        HeaderValue::from_str(&format!("OAuth {}", self.access_token.expose_secret()))
            .unwrap_or_else(|_| HeaderValue::from_static("OAuth invalid"))
    }

    /// Yandex OAuth tokens are user-provisioned static tokens; there is no
    /// refresh-token exchange available to this provider. The reauth hook is
    /// therefore a bounded transient-401 retry with a short backoff.
    async fn reauth(&mut self) -> Result<(), ProviderError> {
        yd_log("401 from Yandex API; backing off before one retry");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        Ok(())
    }

    async fn with_reauth<T, F>(&mut self, mut op: F) -> Result<T, ProviderError>
    where
        F: for<'a> FnMut(&'a mut Self) -> BoxFuture<'a, Result<T, ProviderError>>,
    {
        match op(self).await {
            Err(err) if is_yandex_retryable_auth_error(&err) => {
                self.reauth().await?;
                super::copy_stop::stop_if_requested()?;
                op(self).await
            }
            other => other,
        }
    }

    async fn send_auth_checked(
        &self,
        rb: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ProviderError> {
        let resp = rb
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        if resp.status().as_u16() == 401 {
            return Err(self.parse_error(resp).await);
        }
        Ok(resp)
    }

    async fn send_with_reauth<F>(
        &mut self,
        mut build: F,
    ) -> Result<reqwest::Response, ProviderError>
    where
        F: FnMut(&Self) -> reqwest::RequestBuilder,
    {
        self.with_reauth(|this| {
            let rb = build(this);
            Box::pin(async move { this.send_auth_checked(rb).await })
        })
        .await
    }

    /// Resolve a relative path against current_path with traversal validation.
    fn resolve_path_safe(&self, path: &str) -> Result<String, ProviderError> {
        validate_yd_path(path)?;
        let resolved = if path.is_empty() || path == "." {
            self.current_path.clone()
        } else if path.starts_with('/') || path.starts_with("disk:") {
            path.to_string()
        } else {
            let base = self.current_path.trim_end_matches('/');
            format!("{}/{}", base, path)
        };
        Ok(resolved)
    }

    /// Resolve a relative path (infallible: for backward compat in cd/pwd).
    fn resolve_path(&self, path: &str) -> String {
        self.resolve_path_safe(path)
            .unwrap_or_else(|_| "/".to_string())
    }

    /// The copy request, up to the operation Yandex may answer with (202).
    async fn queue_copy(
        &mut self,
        from: &str,
        to: &str,
    ) -> Result<Option<YandexCopyJob>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);
        let from_encoded = encode_yd_path(&from_resolved);
        let to_encoded = encode_yd_path(&to_resolved);
        let url = format!(
            "{}/resources/copy?from={}&path={}",
            self.api_base(),
            from_encoded,
            to_encoded
        );
        yd_log(&format!("copy: {} -> {}", from_resolved, to_resolved));

        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .post(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if resp.status() != reqwest::StatusCode::ACCEPTED {
            self.finish_resource_operation(resp).await?;
            return Ok(None);
        }
        // Accepted: from here on the copy may be made, whatever fails.
        let followed = async {
            let link = tokio::time::timeout(YANDEX_COPY_ANSWER_TIMEOUT, resp.json::<YdLink>())
                .await
                .map_err(|_| ProviderError::Timeout)?
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
            yandex_operation_url(&link.href)
        }
        .await;
        match followed {
            Ok(url) => Ok(Some(YandexCopyJob {
                client: self.client.clone(),
                auth: self.auth_header(),
                url,
                budget: YANDEX_COPY_TIMEOUT,
            })),
            Err(error) => Err(ProviderError::PartialCopy(format!(
                "Yandex Disk accepted the copy, but it cannot be followed ({error}); it may \
                 still complete, check the destination before copying again"
            ))),
        }
    }

    /// Parse an API error response into a ProviderError.
    async fn parse_error(&self, resp: reqwest::Response) -> ProviderError {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        Self::classify_yandex_error(status, &body)
    }

    /// Move `from` to `to`; with `overwrite` the destination is replaced.
    async fn move_resource(
        &mut self,
        from: &str,
        to: &str,
        overwrite: bool,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);
        if from_resolved == to_resolved {
            return Ok(());
        }
        let from_encoded = encode_yd_path(&from_resolved);
        let to_encoded = encode_yd_path(&to_resolved);
        let url = format!(
            "{}/resources/move?from={}&path={}&overwrite={overwrite}",
            self.api_base(),
            from_encoded,
            to_encoded
        );
        yd_log(&format!("rename: {} -> {}", from_resolved, to_resolved));

        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .post(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        self.finish_resource_operation(resp).await
    }

    /// 202 only acknowledges a queued mutation. Waiting for its operation is
    /// necessary before refreshing trash or checking the benchmark parent for
    /// emptiness (#368); otherwise the just-deleted child can still be listed.
    /// Every `/resources` mutation that can answer 202 goes through here:
    /// delete, trash restore/purge/empty, move, copy and upload-by-url.
    async fn finish_resource_operation(
        &mut self,
        response: reqwest::Response,
    ) -> Result<(), ProviderError> {
        self.finish_resource_operation_within(response, YANDEX_OPERATION_TIMEOUT)
            .await
    }

    /// Same, with an explicit budget. Upload-by-url queues a server-side fetch
    /// of an arbitrary remote URL, which routinely outlives the budget that is
    /// generous for a move or a delete.
    async fn finish_resource_operation_within(
        &mut self,
        response: reqwest::Response,
        budget: std::time::Duration,
    ) -> Result<(), ProviderError> {
        if response.status() != reqwest::StatusCode::ACCEPTED {
            return if response.status().is_success() {
                Ok(())
            } else {
                Err(self.parse_error(response).await)
            };
        }
        tokio::time::timeout(budget, async {
            let link: YdLink = response
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
            let url = yandex_operation_url(&link.href)?;
            loop {
                let response = self
                    .send_with_reauth(|this| {
                        this.client
                            .get(url.clone())
                            .header(AUTHORIZATION, this.auth_header())
                    })
                    .await?;
                if !response.status().is_success() {
                    return Err(self.parse_error(response).await);
                }
                let result: serde_json::Value = response
                    .json()
                    .await
                    .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
                if yandex_operation_done(
                    result.get("status").and_then(|v| v.as_str()).unwrap_or(""),
                )? {
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        })
        .await
        .map_err(|_| ProviderError::Timeout)?
    }

    /// Pure status+body -> ProviderError classifier (extracted from `parse_error`
    /// so it can be unit-tested without a live `reqwest::Response`). Yandex Disk
    /// returns a JSON `{ "error", "description" }`; the body-level `error` string is
    /// tried first (richer, status-independent mapping), then the HTTP status.
    fn classify_yandex_error(status: u16, body: &str) -> ProviderError {
        if let Ok(err) = serde_json::from_str::<YdError>(body) {
            match err.error.as_str() {
                "UnauthorizedError" => {
                    return ProviderError::AuthenticationFailed(yandex_auth_message(
                        &err.description,
                    ));
                }
                "DiskNotFoundError" | "DiskPathDoesntExistsError" => {
                    return ProviderError::NotFound(err.description);
                }
                "DiskResourceAlreadyExistsError" | "PlatformResourceAlreadyExists" => {
                    return ProviderError::AlreadyExists(err.description);
                }
                "DiskPathPointsToRootError" => {
                    return ProviderError::InvalidPath(err.description);
                }
                "DiskStorageQuotaExhaustedError" => {
                    return ProviderError::TransferFailed("Storage quota exhausted".into());
                }
                _ => {}
            }
        }
        match status {
            401 => {
                ProviderError::AuthenticationFailed(yandex_auth_message(&sanitize_api_error(body)))
            }
            403 => ProviderError::PermissionDenied("Forbidden".into()),
            404 => ProviderError::NotFound(sanitize_api_error(body)),
            409 => ProviderError::AlreadyExists(sanitize_api_error(body)),
            429 => ProviderError::ServerError("Rate limit exceeded".into()),
            507 => ProviderError::TransferFailed("Insufficient storage".into()),
            // Preserve the original message shape: `reqwest::StatusCode` Displays as
            // "<code> <reason>", so reconstruct it from the u16.
            _ => ProviderError::ServerError(format!(
                "HTTP {}: {}",
                reqwest::StatusCode::from_u16(status)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|_| status.to_string()),
                sanitize_api_error(body)
            )),
        }
    }

    /// List directory contents with pagination.
    async fn list_path(&mut self, path: &str) -> Result<Vec<YdResource>, ProviderError> {
        let encoded = encode_yd_path(path);
        let mut all_items = Vec::new();
        let mut offset: u64 = 0;
        let limit: u64 = 1000;

        loop {
            let url = format!(
                "{}/resources?path={}&limit={}&offset={}",
                API_BASE, encoded, limit, offset
            );
            yd_log(&format!("LIST {}", url));

            let resp = self
                .send_with_reauth(|this| {
                    this.client
                        .get(&url)
                        .header(AUTHORIZATION, this.auth_header())
                })
                .await?;

            if !resp.status().is_success() {
                return Err(self.parse_error(resp).await);
            }

            let resource: YdResource = resp
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

            if let Some(embedded) = resource.embedded {
                let count = embedded.items.len() as u64;
                all_items.extend(embedded.items);
                let total = embedded.total.unwrap_or(0);
                if total == 0 || offset + count >= total || all_items.len() > 100_000 {
                    break;
                }
                offset += count;
            } else {
                break;
            }
        }

        Ok(all_items)
    }

    /// Get metadata for a single resource.
    async fn get_resource(&mut self, path: &str) -> Result<YdResource, ProviderError> {
        let encoded = encode_yd_path(path);
        let url = format!("{}/resources?path={}", self.api_base(), encoded);
        yd_log(&format!("STAT {}", url));

        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .get(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        resp.json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))
    }

    // ─── Public trash methods (not in StorageProvider trait) ─────────

    /// List trash contents.
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        let mut all_items = Vec::new();
        let mut offset: u64 = 0;
        let limit: u64 = 1000;

        loop {
            let url = format!(
                "{}/trash/resources?path=/&limit={}&offset={}",
                API_BASE, limit, offset
            );
            let resp = self
                .send_with_reauth(|this| {
                    this.client
                        .get(&url)
                        .header(AUTHORIZATION, this.auth_header())
                })
                .await?;

            if !resp.status().is_success() {
                return Err(self.parse_error(resp).await);
            }

            let resource: YdResource = resp
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

            if let Some(embedded) = resource.embedded {
                let count = embedded.items.len() as u64;
                let entries: Vec<RemoteEntry> =
                    embedded.items.iter().map(resource_to_entry).collect();
                all_items.extend(entries);
                let total = embedded.total.unwrap_or(0);
                if total == 0 || offset + count >= total || all_items.len() > 100_000 {
                    break;
                }
                offset += count;
            } else {
                break;
            }
        }

        Ok(all_items)
    }

    /// Restore a resource from trash.
    pub async fn restore_from_trash(&mut self, trash_path: &str) -> Result<(), ProviderError> {
        let encoded = urlencoding::encode(trash_path);
        let url = format!("{}/trash/resources/restore?path={}", API_BASE, encoded);
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .put(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        self.finish_resource_operation(resp).await
    }

    /// Empty the entire trash.
    pub async fn empty_trash(&mut self) -> Result<(), ProviderError> {
        let url = format!("{}/trash/resources", API_BASE);
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .delete(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        self.finish_resource_operation(resp).await
    }

    /// Permanently delete a specific item from trash.
    pub async fn permanent_delete_from_trash(
        &mut self,
        trash_path: &str,
    ) -> Result<(), ProviderError> {
        let encoded = urlencoding::encode(trash_path);
        let url = format!("{}/trash/resources?path={}", API_BASE, encoded);
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .delete(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        self.finish_resource_operation(resp).await
    }

    /// Request a fresh upload-target URL from the Yandex Disk API.
    ///
    /// Yandex returns a short-lived signed URL (`https://uploader<NNN><tag>.disk.yandex.net/upload-target/...`)
    /// that the caller must PUT the body to. The URL has an implicit TTL and
    /// can return 410 Gone if reused after expiration: callers retrying an
    /// upload after a transient failure must re-acquire a new one rather than
    /// re-PUT to the same href.
    async fn acquire_upload_target(&mut self, encoded: &str) -> Result<YdLink, ProviderError> {
        // A test double is plain HTTP on this machine, which the check of the
        // real target below refuses.
        #[cfg(test)]
        if let Some(base) = &self.api_base_override {
            return Ok(serde_json::from_value(
                serde_json::json!({ "href": format!("{base}/target") }),
            )
            .unwrap());
        }
        let url = format!(
            "{}/resources/upload?path={}&overwrite=true",
            API_BASE, encoded
        );
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .get(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        let link: YdLink = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        validate_yd_url(&link.href)?;
        Ok(link)
    }

    /// Y3 fix: chunked Content-Range upload for files larger than
    /// `YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES`. Mirrors the Google Drive
    /// resumable-upload pattern, which Yandex Disk's uploader endpoint
    /// implements via:
    /// - 201 Created: full payload uploaded
    /// - 202 Accepted: partial accept, optional `Range: bytes=0-N` hint for
    ///   the next start offset (ignored: we use our own contiguous offset
    ///   since each chunk is sent in order)
    /// - 4xx (especially 410 Gone): upload-target expired, restart whole
    ///   payload with a fresh upload session
    /// - 5xx / network: per-chunk retry with exponential backoff
    async fn upload_chunked(
        &mut self,
        local_path: &str,
        encoded: &str,
        total: u64,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<(u64, u64)>>,
    ) -> Result<(), ProviderError> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

        if total == 0 {
            // Edge case: zero-byte uploads still need an upload-target PUT
            // with an empty body. Fall back to single-PUT semantics.
            let link = self.acquire_upload_target(encoded).await?;
            let resp = self
                .client
                .put(&link.href)
                .header("Content-Type", "application/octet-stream")
                .body(Vec::<u8>::new())
                .send()
                .await
                .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;
            return if resp.status().is_success() {
                Ok(())
            } else {
                Err(ProviderError::TransferFailed(format!(
                    "Upload failed: HTTP {}",
                    resp.status()
                )))
            };
        }

        let mut maybe_stored: Option<ProviderError> = None;
        for session in 0..=YANDEX_UPLOAD_MAX_SESSION_RESTARTS {
            let link = match self.acquire_upload_target(encoded).await {
                Err(_) if maybe_stored.is_some() && super::copy_stop::stop_requested() => {
                    return Err(stopped_upload(maybe_stored));
                }
                link => link?,
            };
            yd_log(&format!(
                "chunked upload session {}/{}: target acquired ({} bytes total, chunk {})",
                session + 1,
                YANDEX_UPLOAD_MAX_SESSION_RESTARTS + 1,
                total,
                YANDEX_UPLOAD_CHUNK_SIZE_BYTES
            ));

            let mut file = tokio::fs::File::open(local_path)
                .await
                .map_err(ProviderError::IoError)?;

            let mut uploaded: u64 = 0;
            let mut session_failed_with_gone = false;
            let mut session_error: Option<ProviderError> = None;

            'chunks: while uploaded < total {
                let remaining = total - uploaded;
                let chunk_size = remaining.min(YANDEX_UPLOAD_CHUNK_SIZE_BYTES);
                let chunk_end = uploaded + chunk_size - 1;

                file.seek(SeekFrom::Start(uploaded))
                    .await
                    .map_err(ProviderError::IoError)?;
                let mut buf = vec![0u8; chunk_size as usize];
                file.read_exact(&mut buf)
                    .await
                    .map_err(ProviderError::IoError)?;

                let content_range = format!("bytes {}-{}/{}", uploaded, chunk_end, total);

                for chunk_attempt in 1..=YANDEX_UPLOAD_CHUNK_MAX_RETRIES {
                    let req = self
                        .client
                        .put(&link.href)
                        .header("Content-Type", "application/octet-stream")
                        .header("Content-Range", &content_range)
                        // Fixed-length contract kept explicit: a paced body is a
                        // stream, and the length header keeps it unchunked.
                        .header("Content-Length", buf.len().to_string())
                        .body(crate::transfer_dag::throttle::owned_body(
                            buf.clone(),
                            crate::transfer_dag::governor::TransferDirection::Upload,
                        ));

                    match req.send().await {
                        Ok(resp) => {
                            let status = resp.status();
                            let code = status.as_u16();
                            if code == 201 {
                                yd_log(&format!(
                                    "chunked upload complete: {} bytes ({} chunks)",
                                    total,
                                    total.div_ceil(YANDEX_UPLOAD_CHUNK_SIZE_BYTES)
                                ));
                                if let Some(ref tx) = progress_tx {
                                    let _ = tx.send((total, total));
                                }
                                return Ok(());
                            } else if code == 202 {
                                uploaded = chunk_end + 1;
                                if let Some(ref tx) = progress_tx {
                                    let _ = tx.send((uploaded, total));
                                }
                                continue 'chunks;
                            } else if code == 410 || code == 404 {
                                yd_log(&format!(
                                    "chunked upload upload-target gone (HTTP {}): restart session",
                                    code
                                ));
                                session_failed_with_gone = true;
                                session_error = Some(ProviderError::TransferFailed(format!(
                                    "Upload target expired: HTTP {}",
                                    code
                                )));
                                break 'chunks;
                            } else if is_yandex_upload_retryable_status(status)
                                && chunk_attempt < YANDEX_UPLOAD_CHUNK_MAX_RETRIES
                            {
                                let backoff_ms =
                                    YANDEX_UPLOAD_BACKOFF_BASE_MS * (1u64 << (chunk_attempt - 1));
                                yd_log(&format!(
                                    "chunk {}-{} HTTP {} (attempt {}/{}), retry in {} ms",
                                    uploaded,
                                    chunk_end,
                                    status,
                                    chunk_attempt,
                                    YANDEX_UPLOAD_CHUNK_MAX_RETRIES,
                                    backoff_ms
                                ));
                                let error = ProviderError::TransferFailed(format!(
                                    "Upload failed at byte {}: HTTP {}",
                                    uploaded, status
                                ));
                                let refused = chunk_stored_nothing(
                                    yandex_upload_refused(status),
                                    chunk_end,
                                    total,
                                );
                                wait_to_repeat_upload(
                                    backoff_ms,
                                    refused,
                                    error,
                                    &mut maybe_stored,
                                )
                                .await?;
                                continue;
                            } else {
                                return Err(ProviderError::TransferFailed(format!(
                                    "Upload failed at byte {}: HTTP {}",
                                    uploaded, status
                                )));
                            }
                        }
                        Err(e) => {
                            if chunk_attempt < YANDEX_UPLOAD_CHUNK_MAX_RETRIES {
                                let backoff_ms =
                                    YANDEX_UPLOAD_BACKOFF_BASE_MS * (1u64 << (chunk_attempt - 1));
                                yd_log(&format!(
                                    "chunk {}-{} network error (attempt {}/{}): {}. Retry in {} ms",
                                    uploaded,
                                    chunk_end,
                                    chunk_attempt,
                                    YANDEX_UPLOAD_CHUNK_MAX_RETRIES,
                                    e,
                                    backoff_ms
                                ));
                                let refused =
                                    chunk_stored_nothing(e.is_connect(), chunk_end, total);
                                let error = crate::providers::http_send_error(e, |e| {
                                    ProviderError::TransferFailed(e.to_string())
                                });
                                wait_to_repeat_upload(
                                    backoff_ms,
                                    refused,
                                    error,
                                    &mut maybe_stored,
                                )
                                .await?;
                                continue;
                            }
                            return Err(crate::providers::http_send_error(e, |e| {
                                ProviderError::TransferFailed(e.to_string())
                            }));
                        }
                    }
                }
            }

            if !session_failed_with_gone {
                // Either we exited the chunks loop without sending the last
                // chunk (shouldn't happen with the logic above) or every
                // chunk got 202 and the server never returned 201. Surface
                // the last error if we have one, otherwise treat as success.
                if uploaded >= total {
                    return Ok(());
                }
                if let Some(e) = session_error {
                    return Err(e);
                }
                return Err(ProviderError::TransferFailed(format!(
                    "Upload incomplete at byte {}/{}",
                    uploaded, total
                )));
            }
            // Session expired (410): loop and acquire a fresh upload-target.
        }

        Err(ProviderError::TransferFailed(
            "Upload exhausted session restarts (upload-target kept expiring)".to_string(),
        ))
    }
}

// ─── StorageProvider Trait Implementation ─────────────────────────────

/// A copy Yandex Disk runs as an operation of its own. It keeps the token it
/// was accepted with, and nothing of the provider.
struct YandexCopyJob {
    client: reqwest::Client,
    auth: HeaderValue,
    url: reqwest::Url,
    budget: std::time::Duration,
}

impl YandexCopyJob {
    /// Follow the operation to its end. A status read that failed in
    /// transport, or for a busy server, says nothing of the copy: it is read
    /// again, up to `YANDEX_COPY_FAILED_READS` times in a row. A 401 is read
    /// once more after a pause, as the provider's `with_reauth` does: the
    /// token is the user's own and has no refresh.
    async fn finished(&self) -> Result<(), ProviderError> {
        let mut failed_reads = 0;
        let mut login_retried = false;
        loop {
            match self.read_status().await {
                Ok(Err(error)) if !login_retried && is_yandex_retryable_auth_error(&error) => {
                    login_retried = true;
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    continue;
                }
                Ok(done) => {
                    if done? {
                        return Ok(());
                    }
                    failed_reads = 0;
                }
                Err(error) => {
                    failed_reads += 1;
                    if failed_reads >= YANDEX_COPY_FAILED_READS {
                        return Err(error);
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    /// Whether the operation ended, as one read says; the outer error is a
    /// read worth repeating.
    async fn read_status(&self) -> Result<Result<bool, ProviderError>, ProviderError> {
        let response = self
            .client
            .get(self.url.clone())
            .header(AUTHORIZATION, self.auth.clone())
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let error = YandexDiskProvider::classify_yandex_error(status.as_u16(), &body);
            let busy = status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
            return if busy { Err(error) } else { Ok(Err(error)) };
        }
        let result: serde_json::Value = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        Ok(yandex_operation_done(
            result.get("status").and_then(|v| v.as_str()).unwrap_or(""),
        ))
    }
}

#[async_trait]
impl super::ServerCopyJob for YandexCopyJob {
    async fn wait(
        self: Box<Self>,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        // Only reads are dropped when the wait ends early.
        let outcome = tokio::select! {
            biased;
            () = super::copy_stop::stop_asked(observer) => {
                observer.server_job_continues();
                return Err(ProviderError::Cancelled);
            }
            outcome = tokio::time::timeout(self.budget, self.finished()) => outcome,
        };
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(ProviderError::PartialCopy(format!(
                "Yandex Disk accepted the copy, but its end was not confirmed ({error}); check \
                 the destination before copying again"
            ))),
            Err(_) => Err(ProviderError::PartialCopy(format!(
                "Yandex Disk is still copying after {} s; it may complete later, check the \
                 destination before copying again",
                self.budget.as_secs()
            ))),
        }
    }
}

#[async_trait]
impl StorageProvider for YandexDiskProvider {
    fn account_email(&self) -> Option<String> {
        self.connected
            .then(|| self.authenticated_login.clone())
            .flatten()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        self.connected
            .then(|| self.authenticated_account.clone())
            .flatten()
    }

    fn durable_account_identity(&self) -> Option<String> {
        if !self.connected {
            return None;
        }
        self.authenticated_uid
            .clone()
            .or_else(|| self.authenticated_login.clone())
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        let mut endpoint = crate::transfer_dag::EndpointIdentity::new(
            self.provider_type().to_string(),
            self.display_name(),
            self.account_email().unwrap_or_default(),
        );
        if let Some(identity) = self.durable_account_identity() {
            endpoint.account = identity;
        }
        endpoint
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::YandexDisk
    }

    fn display_name(&self) -> String {
        "Yandex Disk".to_string()
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        yd_log("Connecting: verifying token via GET /v1/disk/");

        self.authenticated_account = None;
        self.authenticated_uid = None;
        self.authenticated_login = None;
        self.resume_account = uuid::Uuid::new_v4().to_string();
        let resp = self
            .client
            .get(format!("{}/", self.api_base()))
            .header(AUTHORIZATION, self.auth_header())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        // Verify we can parse the disk info
        let info: YdDiskInfo = resp.json().await.map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("Failed to parse disk info: {}", e))
        })?;
        if let Some(user) = info.user {
            let has_uid = !user.uid.is_empty();
            let has_login = !user.login.is_empty();
            self.authenticated_login = has_login.then(|| user.login.clone());
            if has_uid {
                self.authenticated_uid = Some(user.uid.clone());
                self.resume_account = user.uid;
            }
            if has_uid || has_login {
                self.authenticated_account = Some(self.resume_account.clone());
            }
        }

        self.connected = true;
        yd_log("Connected successfully");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        yd_log("Disconnected");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let items = self.list_path(&resolved).await?;
        Ok(items.iter().map(resource_to_entry).collect())
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        // Verify the path exists and is a directory
        let resource = self.get_resource(&resolved).await?;
        if resource.resource_type != "dir" {
            return Err(ProviderError::InvalidPath(format!(
                "'{}' is not a directory",
                resolved
            )));
        }
        self.current_path = normalize_path(&resource.path);
        yd_log(&format!("cd -> {}", self.current_path));
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path == "/" {
            return Ok(());
        }
        let parent = match self.current_path.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(idx) => self.current_path[..idx].to_string(),
        };
        self.current_path = parent;
        yd_log(&format!("cd_up -> {}", self.current_path));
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
        let resolved = self.resolve_path(remote_path);
        let encoded = encode_yd_path(&resolved);
        yd_log(&format!("download: {} -> {}", resolved, local_path));

        // Step 1: Get download URL
        let url = format!("{}/resources/download?path={}", API_BASE, encoded);
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .get(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        let link: YdLink = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        validate_yd_url(&link.href)?;

        // Step 2: Download from the URL (no auth needed, streaming)
        let resp = self
            .client
            .get(&link.href)
            .send()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Download failed: HTTP {}",
                resp.status()
            )));
        }

        let total = resp.content_length().unwrap_or(0);
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(ProviderError::IoError)?;

        let mut stream = resp.bytes_stream();
        let mut downloaded: u64 = 0;
        use futures_util::StreamExt;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;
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
        yd_log(&format!("download complete: {} bytes", downloaded));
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
        let resolved = self.resolve_path(remote_path);
        let encoded = encode_yd_path(&resolved);

        // Step 1: Get download URL (same as download())
        let url = format!("{}/resources/download?path={}", API_BASE, encoded);
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .get(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        let link: YdLink = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        validate_yd_url(&link.href)?;

        // Step 2: Resumable download (Yandex CDN URLs don't need auth)
        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "yandexdisk",
                self.api_base(),
                &self.resume_account,
                &resolved,
            ),
            |range_header| {
                let mut req = self.client.get(&link.href);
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
        let resolved = self.resolve_path(remote_path);
        let encoded = encode_yd_path(&resolved);

        // Step 1: Get download URL
        let url = format!("{}/resources/download?path={}", API_BASE, encoded);
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .get(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        let link: YdLink = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;
        validate_yd_url(&link.href)?;

        // Step 2: Download with size limit
        let resp = self
            .client
            .get(&link.href)
            .send()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "Download failed: HTTP {}",
                resp.status()
            )));
        }

        response_bytes_with_limit(resp, MAX_DOWNLOAD_TO_BYTES).await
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
        let resolved = self.resolve_path(remote_path);
        let encoded = encode_yd_path(&resolved);
        yd_log(&format!("upload: {} -> {}", local_path, resolved));

        let file_meta = tokio::fs::metadata(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let total = file_meta.len();

        // Forward progress updates from each per-attempt stream to the
        // caller through a serialized channel. On retry the per-attempt
        // counter restarts at 0, which the caller sees as a normal reset
        // before climbing back to `total` on the successful PUT.
        let progress_tx = on_progress.map(|cb| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(u64, u64)>();
            tokio::spawn(async move {
                while let Some((sent, t)) = rx.recv().await {
                    cb(sent, t);
                }
            });
            tx
        });

        // Y3 fix: large payloads must use chunked Content-Range to survive
        // Yandex's mid-stream TCP disconnects on slow upload paths.
        if total > YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES {
            return self
                .upload_chunked(local_path, &encoded, total, progress_tx)
                .await;
        }

        let mut maybe_stored: Option<ProviderError> = None;
        for attempt in 1..=YANDEX_UPLOAD_MAX_ATTEMPTS {
            // Step 1: acquire a fresh upload-target on every attempt. Yandex
            // upload-target URLs are short-lived (signed with TTL); reusing
            // one from a failed attempt risks 410 Gone. The GET itself goes
            // through send_with_reauth which already handles 401-once.
            let link = match self.acquire_upload_target(&encoded).await {
                Ok(link) => link,
                Err(_) if maybe_stored.is_some() && super::copy_stop::stop_requested() => {
                    return Err(stopped_upload(maybe_stored));
                }
                Err(e)
                    if is_yandex_upload_retryable_error(&e)
                        && attempt < YANDEX_UPLOAD_MAX_ATTEMPTS =>
                {
                    let backoff_ms = YANDEX_UPLOAD_BACKOFF_BASE_MS * (1u64 << (attempt - 1));
                    yd_log(&format!(
                        "acquire upload-target failed on attempt {}/{}: {}. Retry in {} ms",
                        attempt, YANDEX_UPLOAD_MAX_ATTEMPTS, e, backoff_ms,
                    ));
                    if super::copy_stop::stopped_during(std::time::Duration::from_millis(
                        backoff_ms,
                    ))
                    .await
                    {
                        return Err(stopped_upload(maybe_stored));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };

            // Step 2: PUT body. ReaderStream takes ownership of the file
            // handle, so we re-open it for every attempt.
            let file = tokio::fs::File::open(local_path)
                .await
                .map_err(ProviderError::IoError)?;

            use futures_util::StreamExt;
            use tokio_util::io::ReaderStream;

            let progress_for_attempt = progress_tx.clone();
            let mut uploaded: u64 = 0;
            let stream = crate::transfer_dag::throttle::throttle_stream(
                ReaderStream::with_capacity(file, 65536),
                crate::transfer_dag::governor::TransferDirection::Upload,
            )
            .map(move |chunk| {
                if let Ok(bytes) = &chunk {
                    uploaded += bytes.len() as u64;
                    if let Some(ref tx) = progress_for_attempt {
                        let _ = tx.send((uploaded, total));
                    }
                }
                chunk
            });

            let body = reqwest::Body::wrap_stream(stream);
            let put_result = self
                .client
                .put(&link.href)
                .header("Content-Type", "application/octet-stream")
                .body(body)
                .send()
                .await;

            match put_result {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() || status.as_u16() == 201 || status.as_u16() == 202 {
                        yd_log(&format!(
                            "upload complete: {} bytes (attempt {}/{})",
                            total, attempt, YANDEX_UPLOAD_MAX_ATTEMPTS,
                        ));
                        return Ok(());
                    }
                    let err =
                        ProviderError::TransferFailed(format!("Upload failed: HTTP {}", status,));
                    if is_yandex_upload_retryable_status(status)
                        && attempt < YANDEX_UPLOAD_MAX_ATTEMPTS
                    {
                        let backoff_ms = YANDEX_UPLOAD_BACKOFF_BASE_MS * (1u64 << (attempt - 1));
                        yd_log(&format!(
                            "upload HTTP {} on attempt {}/{}, retry in {} ms with fresh upload-target",
                            status, attempt, YANDEX_UPLOAD_MAX_ATTEMPTS, backoff_ms,
                        ));
                        let refused = yandex_upload_refused(status);
                        wait_to_repeat_upload(backoff_ms, refused, err, &mut maybe_stored).await?;
                        continue;
                    }
                    return Err(err);
                }
                Err(e) => {
                    let detail = e.to_string();
                    let refused = e.is_connect();
                    let err = crate::providers::http_send_error(e, |e| {
                        ProviderError::TransferFailed(e.to_string())
                    });
                    if attempt < YANDEX_UPLOAD_MAX_ATTEMPTS {
                        let backoff_ms = YANDEX_UPLOAD_BACKOFF_BASE_MS * (1u64 << (attempt - 1));
                        yd_log(&format!(
                            "upload network error on attempt {}/{}: {}. Retry in {} ms with fresh upload-target",
                            attempt, YANDEX_UPLOAD_MAX_ATTEMPTS, detail, backoff_ms,
                        ));
                        wait_to_repeat_upload(backoff_ms, refused, err, &mut maybe_stored).await?;
                        continue;
                    }
                    return Err(err);
                }
            }
        }

        Err(maybe_stored.unwrap_or_else(|| {
            ProviderError::TransferFailed("Upload exhausted retries".to_string())
        }))
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let encoded = encode_yd_path(&resolved);
        let url = format!("{}/resources?path={}", API_BASE, encoded);
        yd_log(&format!("mkdir: {}", resolved));

        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .put(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        // The API documents 201 for a created folder, so this is the same
        // helper doing nothing extra on the answer that actually arrives. It is
        // here so that every `/resources` mutation reaches the poller through
        // one door: `is_success()` swallows a 202 without naming it, which is
        // exactly how this one stayed outside the class while its siblings
        // were fixed.
        self.finish_resource_operation(resp).await
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let encoded = encode_yd_path(&resolved);
        let url = format!("{}/resources?path={}&permanently=true", API_BASE, encoded);
        yd_log(&format!("delete: {}", resolved));

        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .delete(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        self.finish_resource_operation(resp).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        self.refuse_non_empty_dir(path).await?;
        self.delete(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.delete(path).await
    }

    // delete_permanent: not overridden. Yandex Disk's `delete()` already
    // appends `permanently=true` to the API call (hard delete that bypasses
    // trash), so the default Ok(false) no-op is correct: there is nothing
    // left to purge afterwards. The inherent `permanent_delete_from_trash`
    // exists for the separate case of items already in trash from another
    // client.

    /// `resources/move` without `overwrite`, which Yandex then refuses onto
    /// a taken path (409).
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.move_resource(from, to, false).await
    }

    /// `resources/move` with `overwrite=true`: Yandex puts the source in
    /// place of what the destination holds, in one operation. Never across
    /// types: the overwrite would put a file in place of a whole folder.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if self.resolve_path(from) != self.resolve_path(to) {
            let source = self.stat(from).await?;
            match self.stat(to).await {
                Ok(occupant) => {
                    super::refuse_replace_across_types(to, source.is_dir, occupant.is_dir)?
                }
                Err(ProviderError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.move_resource(from, to, true).await
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let resource = self.get_resource(&resolved).await?;
        Ok(resource_to_entry(&resource))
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
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .get(format!("{}/", API_BASE))
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        let info: YdDiskInfo = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        Ok(format!(
            "Yandex Disk | Total: {:.1} GB | Used: {:.1} GB | Trash: {:.1} MB",
            info.total_space as f64 / 1_073_741_824.0,
            info.used_space as f64 / 1_073_741_824.0,
            info.trash_size as f64 / 1_048_576.0,
        ))
    }

    // ─── Optional capabilities ───────────────────────────────────────

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: false,
            supports_password: false,
            supports_permissions: false,
            available_permissions: vec![],
            supports_list_links: true,
            supports_revoke: true,
            max_expiration_secs: None,
        }
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let resource = self.get_resource(&resolved).await?;

        if let Some(ref url) = resource.public_url {
            Ok(vec![ShareLinkInfo {
                id: resolved,
                url: url.clone(),
                created_at: None,
                expires_at: None,
                password_protected: false,
                permissions: Some("public".to_string()),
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
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let encoded = encode_yd_path(&resolved);

        // Publish the resource
        let url = format!("{}/resources/publish?path={}", API_BASE, encoded);
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .put(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        // Fetch updated metadata to get public_url
        let resource = self.get_resource(&resolved).await?;
        let share_url = resource.public_url.ok_or_else(|| {
            ProviderError::ServerError("No public URL returned after publish".into())
        })?;

        let _ = &options; // acknowledge options
        Ok(ShareLinkResult {
            url: share_url,
            password: None,
            expires_at: None,
        })
    }

    async fn remove_share_link(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let encoded = encode_yd_path(&resolved);
        let url = format!("{}/resources/unpublish?path={}", API_BASE, encoded);

        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .put(&url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if resp.status().is_success() {
            Ok(())
        } else {
            Err(self.parse_error(resp).await)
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
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .get(format!("{}/", API_BASE))
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        if !resp.status().is_success() {
            return Err(self.parse_error(resp).await);
        }

        let info: YdDiskInfo = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(e.to_string()))?;

        Ok(StorageInfo {
            used: info.used_space,
            total: info.total_space,
            free: info.total_space.saturating_sub(info.used_space),
            versioning_bytes: None,
        })
    }

    fn supports_checksum(&self) -> bool {
        true
    }

    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut checksums = HashMap::new();
        if let Some(md5) = entry.metadata.get("md5") {
            checksums.insert("md5".to_string(), md5.clone());
        }
        Ok(checksums)
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real `/resources/copy` implementation lives on
        // `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let Some(mut job) = self.queue_copy(from, to).await? else {
            return Ok(());
        };
        // This call holds the provider while it waits, so it waits less.
        job.budget = YANDEX_OPERATION_TIMEOUT;
        super::ServerCopyJob::wait(Box::new(job), &super::NoopServerCopyObserver).await
    }

    async fn start_server_side_copy(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn super::ServerCopyObserver,
    ) -> Result<Option<Box<dyn super::ServerCopyJob>>, ProviderError> {
        super::server_copy_progress::stop_before_write(observer)?;
        let job = self.queue_copy(from, to).await?;
        Ok(job.map(|job| Box::new(job) as Box<dyn super::ServerCopyJob>))
    }

    fn supports_remote_upload(&self) -> bool {
        true
    }

    async fn remote_upload(&mut self, url: &str, dest_path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(dest_path);
        let encoded = encode_yd_path(&resolved);
        let url_encoded = urlencoding::encode(url);
        let api_url = format!(
            "{}/resources/upload?url={}&path={}",
            API_BASE, url_encoded, encoded
        );
        yd_log(&format!("remote_upload: {} -> {}", url, resolved));

        let resp = self
            .send_with_reauth(|this| {
                this.client
                    .post(&api_url)
                    .header(AUTHORIZATION, this.auth_header())
            })
            .await?;

        self.finish_resource_operation_within(resp, YANDEX_REMOTE_FETCH_TIMEOUT)
            .await
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES,
            multipart_part_size: YANDEX_UPLOAD_CHUNK_SIZE_BYTES,
            // Yandex upload-target accepts `Content-Range` only in
            // monotonically increasing order: parallel chunks at random
            // offsets fail with 400. Strict sequential dispatch.
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        }
    }

    // Shaped-graph multipart trait wiring (S3-T05).
    //
    // Yandex Disk's chunked-upload protocol maps onto the multipart trait as:
    //   1. `begin_multipart_upload` → GET `/resources/upload?path=X` to
    //      acquire a short-lived signed upload-target URL. The trait
    //      handle embeds the href alongside the URL-encoded disk path
    //      so callers can re-acquire on 410 Gone without resolving the
    //      destination tree again.
    //   2. `upload_part` → PUT `<href>` with `Content-Range: bytes A-B/T`.
    //      Yandex returns 201 on the final chunk, 202 on intermediate
    //      ones; both are success. 410/404 means the upload-target
    //      expired - we surface a typed error so the runner can decide
    //      whether to rebuild the whole upload from scratch.
    //   3. `complete_multipart_upload` → no-op: Yandex finalises when
    //      the 201 lands on the closing chunk. We still validate part
    //      count so a runner bug surfaces as a typed error.
    //   4. `abort_multipart_upload` → no-op. Yandex GCs unused
    //      upload-targets after their TTL expires.
    async fn begin_multipart_upload(
        &mut self,
        remote_path: &str,
        total_size: u64,
        _content_type: Option<&str>,
        _local_source_path: Option<&str>,
    ) -> Result<MultipartHandle, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        if total_size == 0 {
            return Err(ProviderError::Other(
                "Yandex Disk multipart upload requires non-zero total_size".to_string(),
            ));
        }

        let resolved = self.resolve_path(remote_path);
        let encoded = encode_yd_path(&resolved);
        let url_encoded = urlencoding::encode(&encoded).into_owned();
        let link = self.acquire_upload_target(&url_encoded).await?;

        let meta = YandexMultipartMeta {
            href: link.href,
            encoded_path: url_encoded,
            total: total_size,
            part: yandex_runner_part_size(total_size),
        };
        Ok(MultipartHandle {
            upload_id: meta.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    // DAG-P2-05: Yandex's upload-target PUT is a single send with a known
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
        if part_number == 0 {
            return Err(ProviderError::Other(
                "Yandex Disk upload_part requires 1-based part_number".to_string(),
            ));
        }
        let part_len = body.len();
        if part_len == 0 {
            return Err(ProviderError::Other(
                "Yandex Disk upload_part received empty data".to_string(),
            ));
        }
        let meta = YandexMultipartMeta::decode(&handle.upload_id)?;
        let offset = (part_number as u64 - 1) * meta.part;
        let end = offset
            .checked_add(part_len)
            .ok_or_else(|| ProviderError::Other("Yandex Disk part offset overflow".to_string()))?;
        if end > meta.total {
            return Err(ProviderError::Other(format!(
                "Yandex Disk part {} exceeds declared total: offset {} + len {} > total {}",
                part_number, offset, part_len, meta.total
            )));
        }
        let content_range = format!("bytes {}-{}/{}", offset, end - 1, meta.total);

        let resp = self
            .client
            .put(&meta.href)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Range", content_range)
            // DAG-P2-05: explicit length so the streamed body is fixed-length,
            // never chunked (the ranged PUT requires it).
            .header("Content-Length", part_len.to_string())
            .body(body.into_reqwest_body())
            .send()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        let status = resp.status();
        let code = status.as_u16();
        // 201 = full upload accepted (final chunk).
        // 202 = partial accept (any intermediate chunk).
        // 410/404 = upload-target expired; surface a typed error so the
        // runner can decide whether to rebuild from scratch.
        if code == 201 || code == 202 {
            Ok(UploadedPart {
                part_number,
                etag: String::new(),
            })
        } else if code == 410 || code == 404 {
            Err(ProviderError::TransferFailed(format!(
                "Yandex Disk upload-target expired (HTTP {}): re-acquire required",
                code
            )))
        } else {
            let text = resp.text().await.unwrap_or_default();
            Err(ProviderError::TransferFailed(format!(
                "Yandex Disk chunk {} failed ({}): {}",
                part_number,
                status,
                sanitize_api_error(&text)
            )))
        }
    }

    async fn complete_multipart_upload(
        &mut self,
        handle: MultipartHandle,
        parts: Vec<UploadedPart>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let meta = YandexMultipartMeta::decode(&handle.upload_id)?;
        let expected = meta.total.div_ceil(meta.part).max(1) as usize;
        if parts.len() != expected {
            return Err(ProviderError::TransferFailed(format!(
                "Yandex Disk complete: expected {} parts, runner committed {}",
                expected,
                parts.len()
            )));
        }
        Ok(())
    }

    async fn abort_multipart_upload(
        &mut self,
        _handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        // Yandex Disk has no documented abort for upload-targets; the
        // ephemeral signed URL is GCed automatically when its TTL
        // expires. Returning Ok keeps abort from masking the original
        // transfer error.
        Ok(())
    }
}

// ─── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = YandexDiskProvider::new("t".into(), None);
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::YandexDisk,
            "/opened",
            |path| provider.resolve_path_safe(path).unwrap(),
        );
    }

    /// `/` is the disk's root, also after a `cd`: a search or a listing of the
    /// root used to read the current folder instead.
    #[test]
    fn the_root_is_the_root_after_a_cd() {
        let mut p = YandexDiskProvider::new("fixture".to_string(), None);
        p.current_path = "/docs".to_string();
        assert_eq!(p.resolve_path_safe("/").unwrap(), "/");
        assert_eq!(p.resolve_path_safe(".").unwrap(), "/docs");
    }

    #[tokio::test]
    async fn reconnect_does_not_reuse_an_old_account_when_user_info_is_absent() {
        use super::*;
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|| async { axum::Json(serde_json::json!({})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider =
            YandexDiskProvider::new("token".into(), None).with_test_api_base(&endpoint);
        provider.authenticated_account = Some("old-uid".into());
        provider.authenticated_login = Some("old-login".into());
        provider.connected = true;
        provider.connect().await.unwrap();
        assert!(provider.account_email().is_none());
        assert!(provider.sync_namespace_identity().is_none());
        server.abort();
    }

    #[tokio::test]
    async fn sync_namespace_uses_uid_or_a_connection_id_never_login() {
        use super::*;
        let body = std::sync::Arc::new(std::sync::Mutex::new(serde_json::json!({
            "user": {"uid": "uid-1", "login": "shared@example.test"}
        })));
        let response = body.clone();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || {
                let response = response.clone();
                async move { axum::Json(response.lock().unwrap().clone()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider =
            YandexDiskProvider::new("token".into(), None).with_test_api_base(&endpoint);

        provider.connect().await.unwrap();
        assert_eq!(provider.sync_namespace_identity().as_deref(), Some("uid-1"));
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some("uid-1")
        );
        provider.connect().await.unwrap();
        assert_eq!(provider.sync_namespace_identity().as_deref(), Some("uid-1"));
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some("uid-1")
        );

        body.lock().unwrap()["user"]["uid"] = serde_json::json!("");
        provider.connect().await.unwrap();
        let first_connection = provider.sync_namespace_identity().unwrap();
        assert_ne!(first_connection, "uid-1");
        assert!(!first_connection.contains("shared@example.test"));
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some("shared@example.test")
        );
        assert_eq!(provider.endpoint_identity().account, "shared@example.test");
        provider.connect().await.unwrap();
        assert_ne!(
            provider.sync_namespace_identity().unwrap(),
            first_connection
        );
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some("shared@example.test")
        );

        body.lock().unwrap()["user"]["login"] = serde_json::json!("renamed@example.test");
        provider.connect().await.unwrap();
        let second_connection = provider.sync_namespace_identity().unwrap();
        assert_ne!(first_connection, second_connection);
        assert!(!second_connection.contains("renamed@example.test"));
        assert_eq!(
            provider.account_email().as_deref(),
            Some("renamed@example.test")
        );
        server.abort();
    }

    /// A Yandex Disk double holding the files `/a.txt` and `/b.txt` and the
    /// folder `/d`. A move onto a taken path without `overwrite=true`
    /// answers 409 `DiskResourceAlreadyExistsError`, as Yandex does; any
    /// other move answers 201. Returns a provider on it and every move query.
    async fn provider_on_yandex() -> (
        YandexDiskProvider,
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
                    let query = urlencoding::decode(req.uri().query().unwrap_or(""))
                        .unwrap()
                        .to_string();
                    let arg = |name: &str| {
                        query
                            .split('&')
                            .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                            .unwrap_or("")
                            .to_string()
                    };
                    let kind = |path: &str| match path {
                        "disk:/a.txt" | "disk:/b.txt" => Some("file"),
                        "disk:/d" => Some("dir"),
                        _ => None,
                    };
                    if req.uri().path().ends_with("/resources/move") {
                        seen.lock().unwrap().push(query.clone());
                        return if kind(&arg("path")).is_some() && arg("overwrite") != "true" {
                            (
                                axum::http::StatusCode::CONFLICT,
                                r#"{"error":"DiskResourceAlreadyExistsError","description":"Resource already exists"}"#,
                            )
                                .into_response()
                        } else {
                            (axum::http::StatusCode::CREATED, "{}").into_response()
                        };
                    }
                    let path = arg("path");
                    match kind(&path) {
                        Some(kind) => axum::Json(serde_json::json!({
                            "name": path.rsplit('/').next().unwrap(),
                            "path": path,
                            "type": kind,
                        }))
                        .into_response(),
                        None => (
                            axum::http::StatusCode::NOT_FOUND,
                            r#"{"error":"DiskNotFoundError","description":"Resource not found"}"#,
                        )
                            .into_response(),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = YandexDiskProvider::new("t".to_string(), None);
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        (provider, moves)
    }

    /// A rename moves without `overwrite`, and Yandex refuses a taken path:
    /// AlreadyExists.
    #[tokio::test]
    async fn a_rename_onto_a_taken_path_is_already_exists() {
        let (mut provider, moves) = provider_on_yandex().await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        assert!(moves.lock().unwrap()[0].ends_with("overwrite=false"));
    }

    /// `replace` is the verb for "put this over that" (CLI `edit`, MCP
    /// `remote_edit`): it forwarded to the rename, which Yandex refuses onto
    /// the file it is meant to replace. It now moves with `overwrite=true`.
    #[tokio::test]
    async fn a_replace_moves_with_overwrite() {
        let (mut provider, moves) = provider_on_yandex().await;
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        let moves = moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert!(moves[0].ends_with("overwrite=true"), "{moves:?}");
    }

    /// With `overwrite=true` a file would take the place of a whole folder,
    /// or a folder of a file: both are refused before any move.
    #[tokio::test]
    async fn a_replace_across_file_and_folder_is_refused_before_any_move() {
        let (mut provider, moves) = provider_on_yandex().await;
        for (from, to) in [("/a.txt", "/d"), ("/d", "/b.txt")] {
            let outcome = provider.replace(from, to).await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{from} -> {to}: {outcome:?}"
            );
        }
        {
            let seen_moves = moves.lock().unwrap().clone();
            assert!(seen_moves.is_empty(), "{:?}", seen_moves);
        }
    }

    #[test]
    fn yandex_async_operation_requires_completion_and_a_trusted_url() {
        assert!(!super::yandex_operation_done("in-progress").unwrap());
        assert!(super::yandex_operation_done("success").unwrap());
        assert!(super::yandex_operation_done("failed").is_err());
        assert!(super::yandex_operation_done("").is_err());
        assert!(
            super::yandex_operation_url("https://cloud-api.yandex.net/v1/disk/operations/123")
                .is_ok()
        );
        for url in [
            "http://cloud-api.yandex.net/v1/disk/operations/123",
            "https://evil.test/v1/disk/operations/123",
            "https://cloud-api.yandex.net/other",
            "https://user@cloud-api.yandex.net/v1/disk/operations/123",
        ] {
            assert!(super::yandex_operation_url(url).is_err());
        }
    }

    /// A scope problem is terminal, and it is not a dead token.
    ///
    /// One predicate answered both "should this be retried" and "what do we
    /// tell the user", so every terminal condition came out as "token revoked
    /// or expired: regenerate the OAuth token". Sending the owner of a valid
    /// token to regenerate it is repairing the one thing that works, while the
    /// real cause, a permission the application was never granted, is not
    /// mentioned.
    #[test]
    fn a_scope_refusal_does_not_tell_the_user_to_regenerate_the_token() {
        let msg = super::yandex_auth_message("invalid OAuth scope");
        assert!(
            !msg.contains("Regenerate the OAuth token"),
            "a scope problem sent the user to regenerate a valid token: {msg}"
        );
        assert!(msg.contains("scope"), "the real cause is not named: {msg}");

        // The dead-token sentence is unchanged for a dead token.
        let dead = super::yandex_auth_message("token has been revoked");
        assert!(dead.contains("Regenerate the OAuth token"), "{dead}");

        // And the RETRY decision is untouched: both are still terminal.
        assert!(super::is_yandex_terminal_auth_message(
            "invalid OAuth scope"
        ));
        assert!(super::is_yandex_terminal_auth_message(
            "token has been revoked"
        ));
    }
    use super::*;

    #[test]
    fn test_encode_yd_path_root() {
        assert_eq!(encode_yd_path("/"), "disk:/");
        assert_eq!(encode_yd_path(""), "disk:/");
        assert_eq!(encode_yd_path("disk:/"), "disk:/");
    }

    // Row 4 (#347): the body-level `error` string maps to a rich variant
    // independent of the HTTP status (Yandex returns 409/404 etc. with these).
    #[test]
    fn classify_yandex_error_maps_body_error_codes() {
        let unauth = r#"{"error":"UnauthorizedError","description":"token bad"}"#;
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(401, unauth),
            ProviderError::AuthenticationFailed(_)
        ));

        for code in ["DiskNotFoundError", "DiskPathDoesntExistsError"] {
            let body = format!(r#"{{"error":"{code}","description":"missing"}}"#);
            assert!(
                matches!(
                    YandexDiskProvider::classify_yandex_error(404, &body),
                    ProviderError::NotFound(ref m) if m == "missing"
                ),
                "{code} must map to NotFound"
            );
        }

        for code in [
            "DiskResourceAlreadyExistsError",
            "PlatformResourceAlreadyExists",
        ] {
            let body = format!(r#"{{"error":"{code}","description":"dup"}}"#);
            assert!(
                matches!(
                    YandexDiskProvider::classify_yandex_error(409, &body),
                    ProviderError::AlreadyExists(ref m) if m == "dup"
                ),
                "{code} must map to AlreadyExists"
            );
        }

        let root = r#"{"error":"DiskPathPointsToRootError","description":"is root"}"#;
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(400, root),
            ProviderError::InvalidPath(_)
        ));

        let quota = r#"{"error":"DiskStorageQuotaExhaustedError","description":"full"}"#;
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(507, quota),
            ProviderError::TransferFailed(_)
        ));
    }

    // Row 4 (#347): when the body has no recognised `error` code, the HTTP
    // status drives the variant. The catch-all keeps the `StatusCode` Display form.
    #[test]
    fn classify_yandex_error_falls_back_to_http_status() {
        // Empty/garbage body -> status-only mapping.
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(401, ""),
            ProviderError::AuthenticationFailed(_)
        ));
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(403, ""),
            ProviderError::PermissionDenied(ref m) if m == "Forbidden"
        ));
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(404, "not json"),
            ProviderError::NotFound(_)
        ));
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(409, ""),
            ProviderError::AlreadyExists(_)
        ));
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(429, ""),
            ProviderError::ServerError(ref m) if m == "Rate limit exceeded"
        ));
        assert!(matches!(
            YandexDiskProvider::classify_yandex_error(507, ""),
            ProviderError::TransferFailed(ref m) if m == "Insufficient storage"
        ));
        // Catch-all preserves "HTTP <code> <reason>: <body>".
        match YandexDiskProvider::classify_yandex_error(500, "boom") {
            ProviderError::ServerError(msg) => {
                assert!(msg.contains("HTTP 500 Internal Server Error"), "got: {msg}");
                assert!(msg.contains("boom"), "got: {msg}");
            }
            e => panic!("expected ServerError, got {e:?}"),
        }
    }

    // Compile-time invariants for the chunked upload path. These are
    // expressed as `const _: () = assert!(..)` rather than runtime tests
    // because the operands are all `const` (clippy correctly flags runtime
    // assertions on constant expressions).
    const _: () = {
        // Files <= 32 MiB stay on the original single-PUT path.
        assert!(1024 * 1024 < YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES);
        assert!(10 * 1024 * 1024 < YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES);
        // 100 MiB and 1 GiB must trigger the chunked path.
        assert!(100 * 1024 * 1024 > YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES);
        assert!(1024 * 1024 * 1024 > YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES);
        // The threshold must be at least one chunk wide.
        assert!(YANDEX_UPLOAD_CHUNK_SIZE_BYTES <= YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES);
        // 1 GiB / 8 MiB = 128 chunks (sanity check on chunk granularity).
        assert!((1024u64 * 1024 * 1024).div_ceil(YANDEX_UPLOAD_CHUNK_SIZE_BYTES) == 128);
    };

    #[test]
    fn test_encode_yd_path_segments() {
        assert_eq!(
            encode_yd_path("/Documents/test.txt"),
            "disk:/Documents/test.txt"
        );
        assert_eq!(
            encode_yd_path("/My Files/photo 1.jpg"),
            "disk:/My%20Files/photo%201.jpg"
        );
    }

    #[test]
    fn test_encode_yd_path_with_disk_prefix() {
        assert_eq!(
            encode_yd_path("disk:/Documents/test.txt"),
            "disk:/Documents/test.txt"
        );
    }

    #[test]
    fn test_normalize_path() {
        assert_eq!(normalize_path("disk:/"), "/");
        assert_eq!(normalize_path("disk:/Documents"), "/Documents");
        assert_eq!(normalize_path("disk:/foo/bar.txt"), "/foo/bar.txt");
        assert_eq!(normalize_path("/already/normalized"), "/already/normalized");
    }

    #[test]
    fn test_resource_to_entry_file() {
        let res = YdResource {
            name: "test.txt".to_string(),
            path: "disk:/Documents/test.txt".to_string(),
            resource_type: "file".to_string(),
            size: 1024,
            modified: Some("2024-01-15T10:30:00+00:00".to_string()),
            created: None,
            md5: Some("abc123".to_string()),
            mime_type: Some("text/plain".to_string()),
            public_url: None,
            origin_path: None,
            embedded: None,
        };
        let entry = resource_to_entry(&res);
        assert_eq!(entry.name, "test.txt");
        assert_eq!(entry.path, "/Documents/test.txt");
        assert!(!entry.is_dir);
        assert_eq!(entry.size, 1024);
        assert_eq!(entry.metadata.get("md5"), Some(&"abc123".to_string()));
    }

    #[test]
    fn test_resource_to_entry_dir() {
        let res = YdResource {
            name: "Photos".to_string(),
            path: "disk:/Photos".to_string(),
            resource_type: "dir".to_string(),
            size: 0,
            modified: None,
            created: None,
            md5: None,
            mime_type: None,
            public_url: None,
            origin_path: None,
            embedded: None,
        };
        let entry = resource_to_entry(&res);
        assert!(entry.is_dir);
        assert_eq!(entry.path, "/Photos");
    }

    #[test]
    fn test_resolve_path() {
        let provider = YandexDiskProvider::new("test".into(), Some("/Documents".into()));
        assert_eq!(provider.resolve_path("file.txt"), "/Documents/file.txt");
        assert_eq!(provider.resolve_path("/absolute/path"), "/absolute/path");
        assert_eq!(provider.resolve_path("disk:/something"), "disk:/something");
    }

    /// #1457: `/` is the root from any folder. It read as the current folder,
    /// so the root button and a typed `/` stayed where they were.
    #[tokio::test]
    async fn a_cd_to_the_root_leaves_the_folder() {
        use std::sync::{Arc, Mutex};
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&asked);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let query = urlencoding::decode(req.uri().query().unwrap_or(""))
                        .unwrap()
                        .to_string();
                    seen.lock().unwrap().push(query);
                    axum::Json(serde_json::json!({
                        "name": "disk",
                        "path": "disk:/",
                        "type": "dir",
                    }))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = YandexDiskProvider::new("t".to_string(), None);
        provider.connected = true;
        provider.api_base_override = Some(format!("http://{addr}"));
        provider.current_path = "/a/b".to_string();

        provider.cd("/").await.expect("the root exists");
        server.abort();

        assert_eq!(provider.current_path, "/");
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0], "path=disk:/");
    }

    #[test]
    fn retry_filter_accepts_generic_unauthorized_once() {
        let err = ProviderError::AuthenticationFailed("Unauthorized".into());
        assert!(is_yandex_retryable_auth_error(&err));
    }

    #[test]
    fn retry_filter_rejects_terminal_token_messages() {
        let err = ProviderError::AuthenticationFailed(yandex_auth_message("invalid_token"));
        assert!(!is_yandex_retryable_auth_error(&err));
        let msg = err.to_string();
        assert!(msg.contains("Regenerate the OAuth token"));
    }

    #[test]
    fn upload_retryable_status_accepts_5xx_408_425_429() {
        for code in [500, 501, 502, 503, 504, 408, 425, 429] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(
                is_yandex_upload_retryable_status(status),
                "HTTP {} should be retryable",
                code
            );
        }
    }

    #[test]
    fn upload_retryable_status_rejects_2xx_4xx_terminal() {
        for code in [200, 201, 202, 400, 401, 403, 404, 410, 413] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(
                !is_yandex_upload_retryable_status(status),
                "HTTP {} should NOT be retryable",
                code
            );
        }
    }

    #[test]
    fn upload_retryable_error_accepts_network_server_and_timeout() {
        let net = ProviderError::NetworkError("connection reset".into());
        let srv = ProviderError::ServerError("upstream timeout".into());
        assert!(is_yandex_upload_retryable_error(&net));
        assert!(is_yandex_upload_retryable_error(&srv));
        assert!(is_yandex_upload_retryable_error(&ProviderError::Timeout));
    }

    #[test]
    fn upload_retryable_error_rejects_terminal_classes() {
        let auth = ProviderError::AuthenticationFailed("revoked".into());
        let path = ProviderError::InvalidPath("../traversal".into());
        let parse = ProviderError::ParseError("bad json".into());
        let transfer = ProviderError::TransferFailed("Upload failed: HTTP 413".into());
        assert!(!is_yandex_upload_retryable_error(&auth));
        assert!(!is_yandex_upload_retryable_error(&path));
        assert!(!is_yandex_upload_retryable_error(&parse));
        assert!(!is_yandex_upload_retryable_error(&transfer));
    }

    #[test]
    fn upload_backoff_is_exponential_500ms_base() {
        // Backoff schedule: attempt 1 -> 500 ms, attempt 2 -> 1 s, attempt 3 -> 2 s.
        assert_eq!(YANDEX_UPLOAD_BACKOFF_BASE_MS, 500);
        assert_eq!(YANDEX_UPLOAD_BACKOFF_BASE_MS * (1u64 << 1), 1000);
        assert_eq!(YANDEX_UPLOAD_BACKOFF_BASE_MS * (1u64 << 2), 2000);
        assert_eq!(YANDEX_UPLOAD_MAX_ATTEMPTS, 3);
    }

    // ---- S3-T05 multipart trait wiring ----

    #[test]
    fn yandex_multipart_meta_roundtrip_preserves_fields() {
        let meta = YandexMultipartMeta {
            href: "https://uploader321.disk.yandex.net/upload-target/foo?signature=xyz".to_string(),
            encoded_path: "disk%3A%2Ffoo%2Fbar.bin".to_string(),
            total: 1_073_741_824,
            part: 8 * 1024 * 1024,
        };
        let encoded = meta.encode();
        let decoded = YandexMultipartMeta::decode(&encoded).expect("decode roundtrip");
        assert_eq!(meta, decoded);
    }

    #[test]
    fn yandex_multipart_meta_decode_rejects_garbage() {
        let err = YandexMultipartMeta::decode("not-json").unwrap_err();
        assert!(matches!(err, ProviderError::Other(_)));
    }

    #[test]
    fn yandex_runner_part_size_clamps_and_never_returns_zero() {
        assert_eq!(yandex_runner_part_size(1024), 1024);
        assert_eq!(
            yandex_runner_part_size(YANDEX_UPLOAD_CHUNK_SIZE_BYTES),
            YANDEX_UPLOAD_CHUNK_SIZE_BYTES
        );
        assert_eq!(
            yandex_runner_part_size(50 * 1024 * 1024 * 1024),
            YANDEX_UPLOAD_CHUNK_SIZE_BYTES
        );
        assert_eq!(yandex_runner_part_size(0), 1);
    }

    #[test]
    fn yandex_content_range_math_is_inclusive_zero_based() {
        let part = YANDEX_UPLOAD_CHUNK_SIZE_BYTES;
        let total: u64 = 2 * part + 4096;
        let range = |n: u32| -> String {
            let offset = (n as u64 - 1) * part;
            let len = ((total - offset).min(part)) as usize;
            let end = offset + len as u64;
            format!("bytes {}-{}/{}", offset, end - 1, total)
        };
        assert_eq!(range(1), format!("bytes 0-{}/{}", part - 1, total));
        assert_eq!(
            range(2),
            format!("bytes {}-{}/{}", part, 2 * part - 1, total)
        );
        assert_eq!(
            range(3),
            format!("bytes {}-{}/{}", 2 * part, total - 1, total)
        );
    }

    #[test]
    fn yandex_transfer_hints_advertise_multipart_sequential() {
        // Hints are computed from constants, not state.
        let p = YandexDiskProvider::new("test-token".to_string(), None);
        let hints = p.transfer_optimization_hints();
        assert!(hints.supports_multipart);
        assert_eq!(
            hints.multipart_threshold,
            YANDEX_UPLOAD_CHUNKED_THRESHOLD_BYTES
        );
        assert_eq!(hints.multipart_part_size, YANDEX_UPLOAD_CHUNK_SIZE_BYTES);
        // Content-Range monotonic ⇒ strict sequential dispatch.
        assert_eq!(hints.multipart_max_parallel, 1);
        assert!(hints.supports_resume_download);
        assert!(hints.supports_resume_upload);
    }

    /// A Stop before a failed upload is repeated says "stopped" only when the
    /// file cannot have arrived in any attempt so far: a server error or a lost
    /// answer is still told after a later refusal (CodeRabbit on #1752).
    #[tokio::test]
    async fn a_stop_before_a_repeated_upload_tells_of_a_file_that_may_be_there() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (_, seen) = fixture::serve(|_, _| fixture::reply(200, "")).await;
        for (statuses, refused) in [
            (&[408][..], true),
            (&[425], true),
            (&[429], true),
            (&[429, 429], true),
            (&[500], false),
            (&[502], false),
            (&[503], false),
            (&[504], false),
            (&[500, 429], false),
            (&[500, 429, 429], false),
        ] {
            seen.stop_on(None);
            let mut maybe_stored = None;
            let last = statuses.len() - 1;
            for (nth, status) in statuses.iter().enumerate() {
                let status = reqwest::StatusCode::from_u16(*status).unwrap();
                assert!(is_yandex_upload_retryable_status(status));
                if nth == last {
                    seen.press_stop();
                }
                let wait = wait_to_repeat_upload(
                    if nth == last { 60_000 } else { 1 },
                    yandex_upload_refused(status),
                    ProviderError::TransferFailed(format!("HTTP {status}")),
                    &mut maybe_stored,
                );
                match stoppable(seen.as_ref(), wait).await {
                    Ok(()) => assert!(nth < last, "{statuses:?}"),
                    Err(ProviderError::Cancelled) => assert!(refused, "{statuses:?}"),
                    Err(ProviderError::PartialCopy(message)) => {
                        assert!(!refused, "{statuses:?}");
                        assert!(message.contains("HTTP 5"), "{message}");
                    }
                    other => panic!("{statuses:?}: {other:?}"),
                }
            }
        }
    }

    /// CodeRabbit on #1752: only an attempt at the closing chunk can have
    /// stored a chunked upload, in this session or in one before it.
    #[tokio::test]
    async fn a_stopped_chunked_upload_is_partial_only_after_a_closing_chunk() {
        use crate::providers::copy_stop::{fixture, stoppable};
        // The answer that drops the connection.
        const LOST: u16 = 0;
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut contents = vec![b'.'; YANDEX_UPLOAD_CHUNK_SIZE_BYTES as usize];
        contents.extend_from_slice(b"closing");
        std::fs::write(file.path(), &contents).unwrap();
        let total = contents.len() as u64;

        // Answers to the first chunk, to the closing one, and whether the
        // file may be there once Stop follows the last answer.
        for (first, closing, stored) in [
            (&[500, 202][..], &[429][..], false),
            (&[LOST, 202], &[429], false),
            (&[202], &[500, 429], true),
            (&[202], &[LOST, 429], true),
            (&[202, 202], &[500, 410, 429], true),
        ] {
            let (base, seen) = fixture::serve(move |request, nth| {
                let answers = if request.ends_with("closing") {
                    closing
                } else {
                    first
                };
                match answers[nth.min(answers.len()) - 1] {
                    LOST => panic!("the test drops this connection"),
                    status => fixture::reply(status, ""),
                }
            })
            .await;
            let mut provider = YandexDiskProvider::new("t".to_string(), None);
            provider.connected = true;
            provider.api_base_override = Some(base);
            let path = file.path().to_str().unwrap();
            let upload = provider.upload_chunked(path, "f", total, None);
            let press = async {
                while seen.count("closing") < closing.len() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                seen.press_stop();
            };
            let (outcome, ()) = tokio::join!(stoppable(seen.as_ref(), upload), press);
            match outcome {
                Err(ProviderError::Cancelled) => assert!(!stored, "{first:?} {closing:?}"),
                Err(ProviderError::PartialCopy(_)) => assert!(stored, "{first:?} {closing:?}"),
                other => panic!("{first:?} {closing:?}: {other:?}"),
            }
        }
    }

    /// CodeRabbit on #1752: Yandex accepts the copy and its answer never ends.
    /// The copy may be made, so it is partial, and the wait is bounded.
    #[tokio::test]
    async fn an_accepted_copy_whose_answer_never_ends_is_partial() {
        use crate::providers::copy_stop::fixture;
        let (base, _) = fixture::serve(|_, _| {
            let mut answer = fixture::reply(202, "");
            *answer.body_mut() = axum::body::Body::from_stream(futures_util::stream::pending::<
                Result<bytes::Bytes, std::io::Error>,
            >());
            answer
        })
        .await;
        let mut provider = YandexDiskProvider::new("t".to_string(), None);
        provider.connected = true;
        provider.api_base_override = Some(base);
        let copy = provider.server_side_copy("/a", "/b");
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), copy)
            .await
            .expect("bounded");
        assert!(
            matches!(outcome, Err(ProviderError::PartialCopy(_))),
            "{outcome:?}"
        );
    }

    /// A Stop pressed while Yandex refuses the token does not send the copy
    /// again after the wait; without one it is sent again.
    #[tokio::test]
    async fn a_stop_during_a_refused_login_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        use crate::providers::ProviderError;
        for (stop_on, sent) in [(None, 2), (Some("POST"), 1)] {
            let (base, seen) = fixture::serve(|_, nth| match nth {
                1 => fixture::reply(401, r#"{"error":"UnauthorizedError","description":"no"}"#),
                _ => fixture::reply(201, "{}"),
            })
            .await;
            let mut provider = YandexDiskProvider::new("t".to_string(), None);
            provider.connected = true;
            provider.api_base_override = Some(base);
            seen.stop_on(stop_on);
            let copy = provider.server_side_copy("/a", "/b");
            let outcome = stoppable(seen.as_ref(), copy).await;
            assert_eq!(seen.count("POST"), sent, "{outcome:?}");
            assert_eq!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                sent == 1,
                "{outcome:?}"
            );
        }
    }

    /// A copy Yandex runs as an operation is followed to its end; a Stop ends
    /// the wait and says that the copy goes on, and a wait that runs out is a
    /// partial copy.
    #[tokio::test]
    async fn a_queued_copy_is_followed_and_a_stop_ends_the_wait() {
        use crate::providers::copy_stop::fixture;
        use crate::providers::{ProviderError, ServerCopyJob};
        use std::sync::atomic::Ordering;
        let (base, seen) = fixture::serve(|request, nth| {
            let done = request.contains("/ends") && nth > 1;
            let status = if done { "success" } else { "in-progress" };
            fixture::reply(200, format!(r#"{{"status":"{status}"}}"#))
        })
        .await;
        let job = |path: &str, secs: u64| {
            Box::new(super::YandexCopyJob {
                client: reqwest::Client::new(),
                auth: reqwest::header::HeaderValue::from_static("OAuth t"),
                url: format!("{base}{path}").parse().unwrap(),
                budget: std::time::Duration::from_secs(secs),
            })
        };
        seen.stop_on(None);
        job("/ends", 30).wait(seen.as_ref()).await.expect("ended");
        assert_eq!(seen.count("/ends"), 2);
        let outcome = job("/runs", 0).wait(seen.as_ref()).await;
        assert!(
            matches!(outcome, Err(ProviderError::PartialCopy(_))),
            "{outcome:?}"
        );
        assert_eq!(seen.continues.load(Ordering::SeqCst), 0);
        seen.stop_on(Some("/runs"));
        let outcome = job("/runs", 30).wait(seen.as_ref()).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.continues.load(Ordering::SeqCst), 1);
    }

    /// A copy is still followed after a few failed status reads, and given up
    /// as partial when they go on.
    #[tokio::test]
    async fn a_queued_copy_survives_a_few_failed_reads() {
        use crate::providers::copy_stop::fixture;
        use crate::providers::{ProviderError, ServerCopyJob};
        let (base, seen) = fixture::serve(|request, nth| {
            if request.contains("/recovers") && nth > 2 {
                return fixture::reply(200, r#"{"status":"success"}"#);
            }
            fixture::reply(503, "")
        })
        .await;
        for (path, reads, copied) in [("/recovers", 3, true), ("/down", 5, false)] {
            let job = Box::new(super::YandexCopyJob {
                client: reqwest::Client::new(),
                auth: reqwest::header::HeaderValue::from_static("OAuth t"),
                url: format!("{base}{path}").parse().unwrap(),
                budget: std::time::Duration::from_secs(30),
            });
            let outcome = job.wait(seen.as_ref()).await;
            assert_eq!(seen.count(path), reads);
            assert_eq!(outcome.is_ok(), copied, "{outcome:?}");
            assert!(copied || matches!(outcome, Err(ProviderError::PartialCopy(_))));
        }
    }

    /// Greptile on #1752: one refused login ended the wait of a copy that went
    /// on. It is read once more, as every other request of the provider is;
    /// a second refusal is final.
    #[tokio::test]
    async fn a_queued_copy_survives_one_refused_login() {
        use crate::providers::copy_stop::fixture;
        use crate::providers::{ProviderError, ServerCopyJob};
        let refused = r#"{"error":"UnauthorizedError","description":"no"}"#;
        let (base, seen) = fixture::serve(move |request, nth| {
            if nth == 1 || request.contains("/refused") {
                return fixture::reply(401, refused);
            }
            fixture::reply(200, r#"{"status":"success"}"#)
        })
        .await;
        for (path, copied) in [("/once", true), ("/refused", false)] {
            let job = Box::new(super::YandexCopyJob {
                client: reqwest::Client::new(),
                auth: reqwest::header::HeaderValue::from_static("OAuth t"),
                url: format!("{base}{path}").parse().unwrap(),
                budget: std::time::Duration::from_secs(30),
            });
            let outcome = job.wait(seen.as_ref()).await;
            assert_eq!(seen.count(path), 2);
            assert_eq!(outcome.is_ok(), copied, "{outcome:?}");
            assert!(copied || matches!(outcome, Err(ProviderError::PartialCopy(_))));
        }
    }
}
