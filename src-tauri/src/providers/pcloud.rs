//! pCloud Storage Provider
//!
//! Implements StorageProvider for pCloud using their REST API.
//! Uses OAuth2 for authentication. Supports US and EU regions.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use chrono;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::info;

use super::types::PCloudConfig;
use super::{
    http_retry::{send_with_retry, HttpRetryConfig},
    oauth2::{OAuth2Manager, OAuthConfig},
    sanitize_api_error, MultipartHandle, ProviderError, ProviderType, RemoteEntry,
    ShareLinkCapabilities, ShareLinkInfo, ShareLinkOptions, ShareLinkResult, StorageInfo,
    StorageProvider, UploadedPart,
};

/// pCloud chunked-upload size threshold (S3-T01).
///
/// Below this size the runner uses the single-shot `uploadfile` path, as
/// rclone does for every size; at or above, it switches to the
/// `upload_create`/`upload_write`/`upload_save` session API, so a failure costs
/// one part and not a file this large. The session takes about twice as long:
/// 75 s against 44 s (rclone 34 s) for 320 MiB, and the server closes the
/// connection after each request (Requested 123).
const PCLOUD_MULTIPART_THRESHOLD: u64 = 4 * 1024 * 1024 * 1024;

/// pCloud chunked-upload preferred part size (S3-T01).
///
/// pCloud's `upload_write` accepts any byte-aligned chunk. A part is what a
/// failure costs; each one also pays for a new connection.
const PCLOUD_MULTIPART_PART_SIZE: u64 = 64 * 1024 * 1024;

/// pCloud JSON result code for throttle (often inside HTTP 200).
const PCLOUD_RESULT_THROTTLE: u32 = 4006;

/// pCloud answers `1000 "Log in required."` on its trash endpoints to any OAuth
/// access token, while `listfolder` answers `0` for the same token in the same
/// session. Measured live twice, on 2026-08-27 and again on 2026-09-10, each
/// time with a control call between two refusals to prove the token was valid at
/// that instant, and `userinfo?getauth=1` mints no session token for an OAuth
/// caller, so there is no fallback and no permission to request.
const PCLOUD_RESULT_LOGIN_REQUIRED: u32 = 1000;

/// The one place a pCloud `result` code becomes a `ProviderError`.
///
/// Both `check_response` and the trash mutations go through it, so a code
/// cannot mean one thing on a listing and another on a delete. They used to
/// have two tables: the listing classified through `check_response` while the
/// three mutation endpoints had a single `result != 0` branch that answered
/// `Other`, so an invalid token was an authentication failure on one and a
/// generic failure on the other three. Two tables for one vendor's codes is how
/// they drift apart.
fn classify_pcloud_result(result: u32, error: Option<&str>) -> Option<ProviderError> {
    if result == 0 {
        return None;
    }
    let raw_msg = error
        .map(str::to_string)
        .unwrap_or_else(|| format!("Error code: {result}"));
    let msg = sanitize_api_error(&raw_msg);
    // `msg` with the code it came with, so a run records the number, which
    // pCloud's own text does not carry (a message pCloud left out already
    // names it).
    let with_code = |msg: String| {
        if error.is_some() {
            format!("{msg} (pCloud result {result})")
        } else {
            msg
        }
    };
    Some(match result {
        // 1000: "Log in required", 2000: "Log in failed", 2094: "Invalid access_token"
        1000 | 2000 | 2094 => ProviderError::AuthenticationFailed(msg),
        // 2002: "A component of parent directory does not exist", 2005:
        // "Directory does not exist", 2009: "File not found or invalid
        // file/folder id", 2010: "Invalid path". All are absence conditions:
        // mapping them to NotFound lets `exists()` return Ok(false) (not a
        // propagated error) so a probe for a missing file is a clean
        // negative. Without 2005 here, the AeroCrypt overlay bootstrap probe
        // (`exists(.aeroftp-crypt.json)`) saw a ServerError and failed "could
        // not be unlocked" on pCloud.
        2002 | 2005 | 2009 | 2010 => ProviderError::NotFound(with_code(msg)),
        2003 | 2028 => ProviderError::PermissionDenied(msg),
        2004 => ProviderError::AlreadyExists(msg),
        // 2006: "Folder is not empty", the answer of `deletefolder` to a
        // folder that holds anything: the non-recursive delete did its job.
        2006 => ProviderError::DirectoryNotEmpty(with_code(msg)),
        // 4006: "Throttle limit reached", often inside HTTP 200 JSON.
        // Map through a stable rate-limit phrase so AIMD sees RateLimited.
        PCLOUD_RESULT_THROTTLE => pcloud_throttle_error("API", Some(msg.as_str())),
        // `stat` of a missing path answers "File or folder not found." (live,
        // 2026-09-26) under a code its documentation does not list. The
        // message is the absence; every other code stays an error.
        _ if raw_msg
            .trim()
            .trim_end_matches('.')
            .trim_end()
            .eq_ignore_ascii_case("File or folder not found") =>
        {
            ProviderError::NotFound(with_code(msg))
        }
        _ => ProviderError::ServerError(with_code(msg)),
    })
}

/// The refusal above, said as what it is.
///
/// `check_response` maps 1000 to `AuthenticationFailed`, which is right
/// everywhere else and reads as a broken login here: that is exactly what the
/// reporter saw on #397. The GUI stopped offering the trash button for pCloud,
/// and that is a guard on one door while `pcloud_list_trash`,
/// `pcloud_restore_from_trash` and `pcloud_empty_trash` stay registered and
/// callable, so the truth belongs on the error itself. Only 1000 is
/// reinterpreted: 2000 and 2094 stay authentication failures, because those are
/// what a genuinely bad token returns.
fn trash_refused_to_oauth() -> ProviderError {
    ProviderError::NotSupported(
        "pCloud does not allow its trash to be listed, restored, emptied or purged through an OAuth login, so AeroFTP cannot manage it here. Use the Trash on pcloud.com instead."
            .to_string(),
    )
}

/// Why a pCloud folder AeroFTP deleted stays in the trash.
pub(crate) const PCLOUD_TRASH_NOT_PURGED: &str =
    "pCloud keeps deleted items in its trash and an OAuth login cannot empty it; empty the Trash on pcloud.com to free the space";

/// `upload_write` on one `uploadid` answers result `2068` ("Error writing to
/// upload") when parts do not arrive one after the other (Requested 123), so a
/// file takes one chunk slot, which chains its parts in order. Promotion to
/// `HttpClonePool` is withheld for the same reason; executor stays `LockedSingle`.
#[allow(dead_code)]
const PCLOUD_RESULT_WRITE_ERROR: u32 = 2068;

/// True when a pCloud API `result` code means the request was throttled.
fn pcloud_is_throttle_result(result: u32) -> bool {
    result == PCLOUD_RESULT_THROTTLE
}

/// Provider-boundary throttle error that classifies as typed DAG
/// [`crate::transfer_dag::TransferErrorKind::RateLimited`].
///
/// Controllers must never parse pCloud-specific strings. The message therefore
/// carries a stable `rate limit` phrase (plus the numeric code) so
/// `TransferError::from_provider` maps it once at the adapter boundary.
fn pcloud_throttle_error(context: &str, error: Option<&str>) -> ProviderError {
    let detail = error.unwrap_or("Throttle limit reached");
    ProviderError::TransferFailed(format!(
        "pCloud rate limit (result {}): {}: {}",
        PCLOUD_RESULT_THROTTLE,
        context,
        sanitize_api_error(detail)
    ))
}

/// `error` with `note` added to its text, in the same variant, so the
/// failure the caller sees stays the copy's or the publish's own and the
/// note only says what the staging cleanup may have left behind. The
/// variants that carry no text (`Timeout`, `Cancelled`, `NotConnected`,
/// `TargetChanged`, `RestrictedChar`) come back unchanged: there is
/// nowhere to put the note.
fn error_with_note(error: ProviderError, note: &str) -> ProviderError {
    match error {
        ProviderError::FtpRefused { code, during } => ProviderError::FtpRefused {
            code,
            during: format!("{during}; {note}"),
        },
        ProviderError::ConnectionFailed(m) => {
            ProviderError::ConnectionFailed(format!("{m}; {note}"))
        }
        ProviderError::AuthenticationFailed(m) => {
            ProviderError::AuthenticationFailed(format!("{m}; {note}"))
        }
        ProviderError::HostKeyRejected(m) => ProviderError::HostKeyRejected(format!("{m}; {note}")),
        ProviderError::NotFound(m) => ProviderError::NotFound(format!("{m}; {note}")),
        ProviderError::PermissionDenied(m) => {
            ProviderError::PermissionDenied(format!("{m}; {note}"))
        }
        ProviderError::FileTooLarge(m) => ProviderError::FileTooLarge(format!("{m}; {note}")),
        ProviderError::QuotaExceeded(m) => ProviderError::QuotaExceeded(format!("{m}; {note}")),
        ProviderError::AlreadyExists(m) => ProviderError::AlreadyExists(format!("{m}; {note}")),
        ProviderError::DirectoryNotEmpty(m) => {
            ProviderError::DirectoryNotEmpty(format!("{m}; {note}"))
        }
        ProviderError::InvalidPath(m) => ProviderError::InvalidPath(format!("{m}; {note}")),
        ProviderError::InvalidConfig(m) => ProviderError::InvalidConfig(format!("{m}; {note}")),
        ProviderError::NotSupported(m) => ProviderError::NotSupported(format!("{m}; {note}")),
        ProviderError::TransferFailed(m) => ProviderError::TransferFailed(format!("{m}; {note}")),
        ProviderError::ParallelRefused(m) => ProviderError::ParallelRefused(format!("{m}; {note}")),
        ProviderError::PinRefused(m) => ProviderError::PinRefused(format!("{m}; {note}")),
        ProviderError::NetworkError(m) => ProviderError::NetworkError(format!("{m}; {note}")),
        ProviderError::ParseError(m) => ProviderError::ParseError(format!("{m}; {note}")),
        ProviderError::ServerError(m) => ProviderError::ServerError(format!("{m}; {note}")),
        ProviderError::ConnectionLost(m) => ProviderError::ConnectionLost(format!("{m}; {note}")),
        ProviderError::ReadOnly(m) => ProviderError::ReadOnly(format!("{m}; {note}")),
        ProviderError::Unknown(m) => ProviderError::Unknown(format!("{m}; {note}")),
        ProviderError::Other(m) => ProviderError::Other(format!("{m}; {note}")),
        ProviderError::PartialCopy(m) => ProviderError::PartialCopy(format!("{m}; {note}")),
        ProviderError::CopyRefused(m) => ProviderError::CopyRefused(format!("{m}; {note}")),
        ProviderError::IoError(e) => {
            ProviderError::IoError(std::io::Error::new(e.kind(), format!("{e}; {note}")))
        }
        other @ (ProviderError::TargetChanged
        | ProviderError::NotConnected
        | ProviderError::Cancelled
        | ProviderError::Timeout
        | ProviderError::RestrictedChar { .. }) => {
            tracing::warn!(target: "pcloud", error = %other, "{note}");
            other
        }
    }
}

/// The error a folder copy reports when the publish rename's outcome is
/// uncertain. `keep_timeout`'s rule applies: a step that may be half done
/// describes where things are, not a timeout to retry, and `Timeout`
/// carries no text for `error_with_note` to extend, so it becomes a
/// NetworkError that says the request timed out before the note is added.
fn uncertain_publish_error(error: ProviderError, to: &str, staging: &str) -> ProviderError {
    let error = match error {
        ProviderError::Timeout => {
            ProviderError::NetworkError("the publish request timed out".to_string())
        }
        other => other,
    };
    error_with_note(
        error,
        &format!(
            "the publish may have completed: the copy is at '{to}' or still at '{staging}'; nothing was removed, check the remote state before retrying"
        ),
    )
}

/// The outcome of the publish rename in `server_side_copy`. `Refused`
/// means pCloud answered before anything moved (a read refusal code, or an
/// error before the request went out), so the staging folder is safe to
/// delete. `Uncertain` means the request may have reached pCloud without a
/// readable answer, so the staging folder may already be the published
/// destination and must never be deleted.
enum PublishError {
    Refused(ProviderError),
    Uncertain(ProviderError),
}

/// pCloud folder metadata
/// pCloud dates its items in RFC 2822; every other provider reports ISO 8601.
fn iso_modified<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let date = Option::<String>::deserialize(deserializer)?;
    Ok(date.map(|date| {
        crate::parse_remote_datetime(&date)
            .map(|parsed| parsed.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or(date)
    }))
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct PCloudMetadata {
    name: String,
    #[serde(default)]
    isfolder: bool,
    #[serde(default)]
    isfile: Option<bool>,
    #[serde(default)]
    size: u64,
    #[serde(default, deserialize_with = "iso_modified")]
    modified: Option<String>,
    created: Option<String>,
    path: Option<String>,
    folderid: Option<u64>,
    fileid: Option<u64>,
    /// PA-012: MIME type from pCloud API (e.g. "image/jpeg", "application/pdf")
    contenttype: Option<String>,
    #[serde(default)]
    contents: Option<Vec<PCloudMetadata>>,
}

/// pCloud API response wrapper
#[derive(Debug, Deserialize)]
struct PCloudResponse {
    result: u32,
    #[serde(default)]
    error: Option<String>,
    metadata: Option<PCloudMetadata>,
}

/// pCloud file link response
#[derive(Debug, Deserialize)]
struct PCloudFileLink {
    result: u32,
    #[serde(default)]
    error: Option<String>,
    hosts: Option<Vec<String>>,
    path: Option<String>,
}

/// pCloud user info
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct PCloudUserInfo {
    result: u32,
    quota: Option<u64>,
    usedquota: Option<u64>,
}

/// pCloud public link response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct PCloudPubLink {
    result: u32,
    #[serde(default)]
    error: Option<String>,
    link: Option<String>,
    /// PA-001: linkid returned by getfilepublink, needed for deletepublink
    linkid: Option<u64>,
    #[serde(default)]
    haspassword: bool,
    #[serde(default)]
    expires: Option<String>,
}

/// PA-001: Response for listpublinks containing all public links
#[derive(Debug, Deserialize)]
struct PCloudPubLinksResponse {
    result: u32,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    publinks: Vec<PCloudPubLinkEntry>,
}

/// PA-001: Individual public link entry from listpublinks
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct PCloudPubLinkEntry {
    linkid: u64,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    haspassword: bool,
    /// Only on a link that has one.
    #[serde(default)]
    expires: Option<String>,
    #[serde(default, deserialize_with = "iso_modified")]
    created: Option<String>,
    #[serde(default, deserialize_with = "iso_modified")]
    modified: Option<String>,
    /// Metadata contains the path for the linked file/folder
    metadata: Option<PCloudPubLinkMeta>,
}

/// PA-001: Minimal metadata within a public link entry
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct PCloudPubLinkMeta {
    /// Absent from the live answers of 2027-01-01: the ids say which file.
    path: Option<String>,
    name: Option<String>,
    fileid: Option<u64>,
    folderid: Option<u64>,
}

/// A public link as pCloud states it. It gives no access level: a link to a
/// file only reads it.
fn stated_link(haspassword: bool, expires: Option<&str>) -> super::StatedShareLink {
    super::StatedShareLink {
        // These links only read: pCloud has no other kind, and says nothing.
        edit: Some(false),
        password: haspassword,
        expires_at: expires
            .and_then(crate::parse_remote_datetime)
            .map(|at| at.to_utc()),
    }
}

/// pCloud thumb link response
#[derive(Debug, Deserialize)]
struct PCloudThumbLink {
    result: u32,
    #[serde(default)]
    error: Option<String>,
    hosts: Option<Vec<String>>,
    path: Option<String>,
}

/// PA-008: pCloud upload response (different structure from standard PCloudResponse)
#[derive(Debug, Deserialize)]
struct PCloudUploadResponse {
    result: u32,
    #[serde(default)]
    error: Option<String>,
}

/// `upload_create` response carrying the chunked-session id (S3-T01).
#[derive(Debug, Deserialize)]
struct PCloudUploadCreateResponse {
    result: u32,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    uploadid: Option<u64>,
}

/// Side-band metadata embedded in `MultipartHandle.upload_id` for the
/// pCloud chunked path. Carries everything `upload_part` and
/// `complete_multipart_upload` need to derive the per-chunk byte offset,
/// commit folder, and final file name without a second resolve round-trip.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PCloudMultipartMeta {
    uploadid: u64,
    folderid: u64,
    name: String,
    total: u64,
    part: u64,
    /// The local file's date, in seconds, kept at `upload_save`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtime: Option<i64>,
}

impl PCloudMultipartMeta {
    fn encode(&self) -> String {
        // Infallible: every field is JSON-serialisable. Falling back to
        // an empty string would surface as a decode error downstream.
        serde_json::to_string(self).unwrap_or_default()
    }

    fn decode(raw: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(raw).map_err(|e| {
            ProviderError::Other(format!("pCloud multipart handle decode failed: {}", e))
        })
    }
}

/// Compute the per-chunk size the runner should slice `total` bytes into.
///
/// Mirrors `gdrive_runner_part_size` / `dropbox_runner_part_size`: clamps to
/// the advertised `PCLOUD_MULTIPART_PART_SIZE` and never returns zero, so a
/// `total < part_size` upload always produces exactly one chunk.
fn pcloud_runner_part_size(total: u64) -> u64 {
    PCLOUD_MULTIPART_PART_SIZE.min(total.max(1))
}

/// pCloud Storage Provider
pub struct PCloudProvider {
    config: PCloudConfig,
    oauth_manager: OAuth2Manager,
    client: reqwest::Client,
    connected: bool,
    current_path: String,
    /// Authenticated user email
    account_email: Option<String>,
    account_id: Option<u64>,
    /// Server profile identifier owning these OAuth tokens. Empty when the
    /// caller has not bound a profile (legacy singleton key path). Issue #214.
    profile_id: String,
    /// Test-only API base. `None` keeps production region URL from config.
    /// Production connect paths never set this.
    #[cfg(test)]
    api_base_override: Option<String>,
    /// Test-only bearer token for local HTTP fixtures (bypasses vault).
    /// Never set on production connect paths; never logged or put in handles.
    #[cfg(test)]
    test_access_token: Option<String>,
}

impl PCloudProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(mut config: PCloudConfig) -> Self {
        // Keep the host, token and receipt on the same spelling. A profile
        // can say "EU", which the export reads as Europe but api_base does not.
        config.region = if config.region.trim().eq_ignore_ascii_case("eu") {
            "eu".to_string()
        } else {
            "us".to_string()
        };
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
            oauth_manager: OAuth2Manager::new(),
            client,
            connected: false,
            current_path: "/".to_string(),
            account_email: None,
            account_id: None,
            profile_id: String::new(),
            #[cfg(test)]
            api_base_override: None,
            #[cfg(test)]
            test_access_token: None,
        }
    }

    /// Connected to `account_id` in `region` for unit tests (no network).
    #[cfg(test)]
    pub(crate) fn connected_as_for_test(region: &str, account_id: u64) -> Self {
        let mut p = Self::connected_for_test(PCloudConfig::new("client-id", "secret", region));
        p.account_id = Some(account_id);
        p
    }

    /// Connected provider for unit tests (no network).
    #[cfg(test)]
    fn connected_for_test(config: PCloudConfig) -> Self {
        let mut p = Self::new(config);
        p.connected = true;
        p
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

    /// Build the OAuth2 config bound to this provider's profile so the vault
    /// honours per-profile token storage (issue #214).
    fn oauth_config(&self) -> OAuthConfig {
        OAuthConfig::pcloud(
            &self.config.client_id,
            &self.config.client_secret,
            &self.config.region,
        )
        .with_profile_id(&self.profile_id)
    }

    /// The account of the token, asked of the host of the current region.
    async fn user_info(&self, token: &str) -> Result<serde_json::Value, ProviderError> {
        let url = format!("{}/userinfo", self.api_base());
        let resp = self
            .get_with_retry(&url, &format!("Bearer {token}"))
            .await?;

        // Only a refusal of the token says it may belong to the other host: a
        // server that is down or throttling says nothing about it.
        let status = resp.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(ProviderError::AuthenticationFailed(
                "pCloud authentication failed".to_string(),
            ));
        }
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "pCloud answered HTTP {status} when asked for the account"
            )));
        }

        // pCloud returns HTTP 200 even for errors: must check JSON result field
        let body: serde_json::Value = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        let result = body["result"].as_i64().unwrap_or(0);
        match classify_pcloud_result(
            u32::try_from(result).unwrap_or(u32::MAX),
            body["error"].as_str(),
        ) {
            Some(refused) => Err(refused),
            None => Ok(body),
        }
    }

    /// The region whose host answers this account: after [`Self::connect`],
    /// the one that accepted the token.
    pub(crate) fn region(&self) -> &str {
        &self.config.region
    }

    /// Keep the region that accepted the token with it, for what reads it
    /// without connecting: an export, or the next open. A failure costs only
    /// one more request then.
    fn keep_region_with_token(&self, token: &str) {
        #[cfg(test)]
        if self.test_access_token.is_some() {
            return;
        }
        if let Err(e) =
            self.oauth_manager
                .keep_token_region(&self.oauth_config(), token, self.region())
        {
            tracing::warn!("The pCloud region was not saved with its token: {e}");
        }
    }

    /// Production region base, or the test-only local fixture base when set.
    fn api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(ref base) = self.api_base_override {
            return base.as_str();
        }
        self.config.api_base()
    }

    /// URL on a content host that a pCloud file link names. Tests that point
    /// the API at a local fixture get plain http, so the fixture can serve
    /// the content too.
    fn content_url(&self, host: &str, path: &str) -> String {
        #[cfg(test)]
        if self
            .api_base_override
            .as_deref()
            .is_some_and(|base| base.starts_with("http://"))
        {
            return format!("http://{host}{path}");
        }
        format!("https://{host}{path}")
    }

    /// A content host answering with anything but 200 does not serve the
    /// whole file, and reqwest returns it like any other response.
    async fn content_response(resp: reqwest::Response) -> Result<reqwest::Response, ProviderError> {
        let status = resp.status();
        // A whole file comes with 200: a 204 has no body and a 206 only part.
        if status == reqwest::StatusCode::OK {
            return Ok(resp);
        }
        // Any other success carries file bytes, not an error page.
        if status.is_success() {
            return Err(ProviderError::TransferFailed(format!(
                "pCloud content host answered HTTP {status}: not the whole file"
            )));
        }
        let excerpt = super::error_body_excerpt(resp, 200).await;
        Err(ProviderError::TransferFailed(format!(
            "pCloud content host answered HTTP {status}: {}",
            sanitize_api_error(&excerpt)
        )))
    }

    /// Get Authorization header with Bearer token (token never exposed in URL)
    async fn auth_header(&self) -> Result<String, ProviderError> {
        Ok(format!("Bearer {}", self.access_token().await?))
    }

    async fn access_token(&self) -> Result<String, ProviderError> {
        use secrecy::ExposeSecret;
        #[cfg(test)]
        if let Some(ref tok) = self.test_access_token {
            return Ok(tok.clone());
        }
        let config = self.oauth_config();
        let secret = self
            .oauth_manager
            .get_valid_token(&config)
            .await
            .map_err(|e| {
                if matches!(e, ProviderError::TargetChanged) {
                    e
                } else {
                    ProviderError::AuthenticationFailed(format!("pCloud token error: {}", e))
                }
            })?;
        Ok(secret.expose_secret().to_string())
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

    fn resolve_path(&self, path: &str) -> String {
        if path == "." || path.is_empty() {
            self.current_path.clone()
        } else if path.starts_with('/') {
            Self::normalize_path(path)
        } else {
            let base = if self.current_path == "/" {
                String::new()
            } else {
                self.current_path.clone()
            };
            Self::normalize_path(&format!("{}/{}", base, path))
        }
    }

    /// GAP-A01/PA-010: Send GET request with retry on 429/5xx via http_retry.rs
    async fn get_with_retry(
        &self,
        url: &str,
        auth: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        self.get_with_policy(url, auth, HttpRetryConfig::default())
            .await
    }

    /// Retry a failed connection, or an explicit HTTP 429, within the budget.
    /// A 429 was refused, so the upload was not stored. Retry-After sets the
    /// wait when present; otherwise the shared backoff applies. Any other
    /// response, a timeout, or a failure after the body starts returns
    /// immediately. Each attempt rebuilds the entire body.
    async fn send_upload_after_connect_failure<F, Fut>(
        build: F,
        config: &HttpRetryConfig,
    ) -> Result<reqwest::Response, ProviderError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::RequestBuilder, ProviderError>>,
    {
        super::http_retry::send_rebuilt_async(
            build,
            config,
            |error| {
                super::http_send_error(error, |error| {
                    ProviderError::NetworkError(sanitize_api_error(
                        &error.without_url().to_string(),
                    ))
                })
            },
            true,
        )
        .await
    }

    /// pCloud's create/copy/upload-save commands are GET RPCs, not reads.
    async fn get_after_refusal(
        &self,
        url: &str,
        auth: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        let response = self
            .get_with_policy(url, auth, HttpRetryConfig::default().refused_only())
            .await?;
        Self::check_ambiguous_write(response)
    }

    async fn get_with_policy(
        &self,
        url: &str,
        auth: &str,
        config: HttpRetryConfig,
    ) -> Result<reqwest::Response, ProviderError> {
        let request = self
            .client
            .get(url)
            .header("Authorization", auth)
            .build()
            .map_err(|e| {
                ProviderError::NetworkError(format!("Failed to build request: {}", e.without_url()))
            })?;

        let sent = send_with_retry(&self.client, request, &config).await;
        super::copy_stop::refusal_kept(&sent)?;
        sent.map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))
    }

    /// Send GET with access_token as query param (no Authorization header).
    /// Some pCloud endpoints (trash, revisions) reject Bearer header auth.
    async fn get_with_token_param(
        &self,
        base_url: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        self.get_with_token_policy(base_url, HttpRetryConfig::default())
            .await
    }

    async fn get_after_refusal_with_token_param(
        &self,
        url: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        let response = self
            .get_with_token_policy(url, HttpRetryConfig::default().refused_only())
            .await?;
        Self::check_ambiguous_write(response)
    }

    fn check_ambiguous_write(
        response: reqwest::Response,
    ) -> Result<reqwest::Response, ProviderError> {
        if response.status().is_server_error() {
            return Err(ProviderError::ServerError(format!(
                "pCloud operation returned {}; it may have completed. Check the remote state before retrying.", response.status()
            )));
        }
        Ok(response)
    }

    async fn get_with_token_policy(
        &self,
        base_url: &str,
        config: HttpRetryConfig,
    ) -> Result<reqwest::Response, ProviderError> {
        use secrecy::ExposeSecret;
        #[cfg(test)]
        let token_raw: String = if let Some(ref tok) = self.test_access_token {
            tok.clone()
        } else {
            let config = self.oauth_config();
            self.oauth_manager
                .get_valid_token(&config)
                .await
                .map_err(|e| {
                    if matches!(e, ProviderError::TargetChanged) {
                        e
                    } else {
                        ProviderError::AuthenticationFailed(format!("pCloud token error: {}", e))
                    }
                })?
                .expose_secret()
                .to_string()
        };
        #[cfg(not(test))]
        let token_raw: String = {
            let config = self.oauth_config();
            self.oauth_manager
                .get_valid_token(&config)
                .await
                .map_err(|e| {
                    if matches!(e, ProviderError::TargetChanged) {
                        e
                    } else {
                        ProviderError::AuthenticationFailed(format!("pCloud token error: {}", e))
                    }
                })?
                .expose_secret()
                .to_string()
        };
        let sep = if base_url.contains('?') { "&" } else { "?" };
        let url = format!("{}{}access_token={}", base_url, sep, token_raw);
        let request = self.client.get(&url).build().map_err(|e| {
            ProviderError::NetworkError(format!("Failed to build request: {}", e.without_url()))
        })?;

        send_with_retry(&self.client, request, &config)
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))
    }

    /// Recursively collect entries matching a pattern
    fn collect_matching(
        &self,
        meta: &PCloudMetadata,
        base_path: &str,
        pattern: &str,
        results: &mut Vec<RemoteEntry>,
    ) {
        if let Some(contents) = &meta.contents {
            for item in contents {
                let item_path = if base_path == "/" {
                    format!("/{}", item.name)
                } else {
                    format!("{}/{}", base_path, item.name)
                };

                if super::matches_find_pattern(&item.name, pattern) {
                    results.push(RemoteEntry {
                        name: item.name.clone(),
                        path: item_path.clone(),
                        is_dir: item.isfolder,
                        size: item.size,
                        modified: item.modified.clone(),
                        permissions: None,
                        owner: None,
                        group: None,
                        is_symlink: false,
                        link_target: None,
                        // PA-012: Populate MIME type from pCloud contenttype field
                        mime_type: item.contenttype.clone(),
                        metadata: Default::default(),
                    });
                }

                if item.isfolder {
                    self.collect_matching(item, &item_path, pattern, results);
                }
            }
        }
    }

    /// `deletepublink` for one link, by the `linkid` pCloud assigned it.
    async fn delete_publink(&mut self, link_id: u64) -> Result<(), ProviderError> {
        let auth = self.auth_header().await?;
        let delete_url = format!("{}/deletepublink?linkid={}", self.api_base(), link_id);
        let resp: PCloudResponse = self
            .get_after_refusal(&delete_url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&resp)
    }

    /// Every public link of the account.
    async fn public_links(&self) -> Result<Vec<PCloudPubLinkEntry>, ProviderError> {
        let auth = self.auth_header().await?;
        let list_url = format!("{}/listpublinks", self.api_base());
        let links: PCloudPubLinksResponse = self
            .get_with_retry(&list_url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        if links.result != 0 {
            return Err(ProviderError::Other(sanitize_api_error(
                &links
                    .error
                    .unwrap_or_else(|| "Failed to list public links".to_string()),
            )));
        }
        Ok(links.publinks)
    }

    /// The public links of the item at `resolved`.
    async fn public_links_of(
        &self,
        resolved: &str,
    ) -> Result<Vec<PCloudPubLinkEntry>, ProviderError> {
        let links = self.public_links().await?;
        self.links_on(links, resolved).await
    }

    /// Those of `links` that are on the item at `resolved`. The list names an
    /// item by its id and gives no path, so the id is read from `stat`, or from
    /// `listfolder` for a folder that `stat` does not know.
    async fn links_on(
        &self,
        mut links: Vec<PCloudPubLinkEntry>,
        resolved: &str,
    ) -> Result<Vec<PCloudPubLinkEntry>, ProviderError> {
        if links.is_empty() {
            return Ok(links);
        }
        let auth = self.auth_header().await?;
        let url = format!(
            "{}/stat?path={}",
            self.api_base(),
            urlencoding::encode(resolved)
        );
        let mut item: PCloudResponse = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        match Self::check_response(&item) {
            Err(ProviderError::NotFound(_)) => item = self.folder_answer(resolved, &auth).await?,
            checked => checked?,
        }
        let (fileid, folderid) = item
            .metadata
            .map_or((None, None), |item| (item.fileid, item.folderid));
        links.retain(|link| {
            let meta = link.metadata.as_ref();
            let path = meta
                .and_then(|m| m.path.as_deref())
                .or(link.path.as_deref());
            path == Some(resolved)
                || (fileid.is_some() && meta.and_then(|m| m.fileid) == fileid)
                || (folderid.is_some() && meta.and_then(|m| m.folderid) == folderid)
        });
        Ok(links)
    }

    /// What `listfolder` answers for the folder at `resolved`, without what is
    /// in it.
    async fn folder_answer(
        &self,
        resolved: &str,
        auth: &str,
    ) -> Result<PCloudResponse, ProviderError> {
        let url = format!(
            "{}/listfolder?path={}&nofiles=1",
            self.api_base(),
            urlencoding::encode(resolved)
        );
        let answer: PCloudResponse = self
            .get_with_retry(&url, auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&answer)?;
        Ok(answer)
    }

    /// Check pCloud API response for errors (PA-014: sanitized messages)
    fn check_response(resp: &PCloudResponse) -> Result<(), ProviderError> {
        match classify_pcloud_result(resp.result, resp.error.as_deref()) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// `deletefolder` (refuses a folder that is not empty) or
    /// `deletefolderrecursive` on `path`, with pCloud's own error.
    async fn delete_folder_call(&mut self, call: &str, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/{call}?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        Self::check_response(&resp)?;
        Ok(())
    }

    /// `deletefolder` or `deletefolderrecursive` on `folderid`, with pCloud's
    /// own error. Addressed by id, never by path, so it can only ever reach
    /// the folder the caller resolved.
    async fn delete_folder_by_id(&self, call: &str, folderid: u64) -> Result<(), ProviderError> {
        let url = format!("{}/{call}?folderid={folderid}", self.api_base());
        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&resp)
    }

    /// Remove the staging folder after a failure that certainly left it in
    /// place, folding a failed cleanup into the error: the operation's own
    /// message stays first and the note says what may remain, without
    /// reflecting provider-supplied cleanup text that may contain credentials.
    async fn remove_staging_or_note(
        &self,
        staging_id: u64,
        staging_path: &str,
        error: ProviderError,
    ) -> ProviderError {
        match super::copy_stop::finish_anyway(
            self.delete_folder_by_id("deletefolderrecursive", staging_id),
        )
        .await
        {
            Ok(()) => error,
            Err(_) => error_with_note(
                error,
                &format!("removing the partial copy at '{staging_path}' failed too, it may remain"),
            ),
        }
    }

    /// `renamefile` or `renamefolder` from `from` to `to`, by the source's
    /// type, with pCloud's own error.
    async fn rename_on_server(
        &self,
        from: &str,
        to: &str,
        is_dir: bool,
    ) -> Result<(), ProviderError> {
        let auth = self.auth_header().await?;
        let url = format!(
            "{}/{}?path={}&topath={}",
            self.api_base(),
            if is_dir { "renamefolder" } else { "renamefile" },
            urlencoding::encode(from),
            urlencoding::encode(to)
        );
        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&resp)
    }

    /// `renamefolder` moving the folder `folderid` to `to` (already resolved,
    /// no trailing slash), split by outcome: a refusal pCloud answered is
    /// `Refused`, while a lost answer, a 5xx or an unreadable body is
    /// `Uncertain` because the rename may have committed. pCloud refuses a
    /// taken name on its own (2004), so a destination that appeared while
    /// the copy ran is never merged into.
    async fn rename_folder_by_id(&self, folderid: u64, to: &str) -> Result<(), PublishError> {
        let auth = self.auth_header().await.map_err(PublishError::Refused)?;
        let url = format!(
            "{}/renamefolder?folderid={}&topath={}",
            self.api_base(),
            folderid,
            urlencoding::encode(to)
        );
        let request = self
            .client
            .get(&url)
            .header("Authorization", auth)
            .build()
            .map_err(|e| {
                PublishError::Refused(ProviderError::NetworkError(format!(
                    "Failed to build request: {}",
                    e.without_url()
                )))
            })?;
        let response = send_with_retry(
            &self.client,
            request,
            &HttpRetryConfig::default().refused_only(),
        )
        .await
        .map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))
        .map_err(PublishError::Uncertain)?;
        let response = Self::check_ambiguous_write(response).map_err(PublishError::Uncertain)?;
        let resp: PCloudResponse = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))
            .map_err(PublishError::Uncertain)?;
        Self::check_response(&resp).map_err(PublishError::Refused)
    }

    /// `folderid` of an existing directory by path; `NotFound` when pCloud
    /// reports it missing. Creates nothing.
    async fn folder_id(&self, dir_path: &str) -> Result<u64, ProviderError> {
        let normalised = if dir_path.is_empty() {
            "/".to_string()
        } else {
            Self::normalize_path(dir_path)
        };
        let url = format!(
            "{}/listfolder?path={}&nofiles=1",
            self.api_base(),
            urlencoding::encode(&normalised)
        );
        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&resp)?;
        resp.metadata.and_then(|m| m.folderid).ok_or_else(|| {
            ProviderError::Other(format!(
                "pCloud listfolder for '{}' returned no folderid",
                normalised
            ))
        })
    }

    /// `createfolder` (refuses an existing folder) returning the new
    /// `folderid`. `get_after_refusal`, like `mkdir`.
    async fn create_folder_returning_id(&mut self, dir_path: &str) -> Result<u64, ProviderError> {
        let resolved = self.resolve_path(dir_path);
        let url = format!(
            "{}/createfolder?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );
        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&resp)?;
        match resp.metadata.and_then(|m| m.folderid) {
            Some(id) => Ok(id),
            // createfolder succeeded but named no folderid. The empty
            // folder it made is left in place: removing it by path could
            // hit a folder another client put at the same path, and the
            // staging name changes on every retry, so the leftover does
            // not block the next attempt.
            None => Err(ProviderError::Other(format!(
                "pCloud createfolder for '{resolved}' returned no folderid; the empty folder it made was left in place and may remain"
            ))),
        }
    }

    /// Look up the `folderid` of a directory by path, creating the directory
    /// (idempotently) if pCloud reports it missing.
    ///
    /// Used by the shaped-graph multipart wiring (S3-T01) so
    /// `complete_multipart_upload` has a folder id to pass to
    /// `upload_save` without a second resolve round-trip.
    async fn resolve_or_create_folder_id(&self, dir_path: &str) -> Result<u64, ProviderError> {
        let normalised = if dir_path.is_empty() {
            "/".to_string()
        } else {
            Self::normalize_path(dir_path)
        };
        match self.folder_id(dir_path).await {
            Ok(id) => Ok(id),
            Err(ProviderError::NotFound(_)) => {
                // Create the missing parent and re-resolve.
                let create_url = format!(
                    "{}/createfolderifnotexists?path={}",
                    self.api_base(),
                    urlencoding::encode(&normalised)
                );
                let auth = self.auth_header().await?;
                let create_resp: PCloudResponse = self
                    .get_with_retry(&create_url, &auth)
                    .await?
                    .json()
                    .await
                    .map_http_err(|e| {
                        ProviderError::ParseError(sanitize_api_error(&e.to_string()))
                    })?;
                Self::check_response(&create_resp)?;
                create_resp
                    .metadata
                    .and_then(|m| m.folderid)
                    .ok_or_else(|| {
                        ProviderError::Other(format!(
                            "pCloud createfolderifnotexists for '{}' returned no folderid",
                            normalised
                        ))
                    })
            }
            Err(other) => Err(other),
        }
    }

    /// Open a chunked-upload session and return the server-issued `uploadid`.
    ///
    /// Used by `begin_multipart_upload`. Fails fast if pCloud returns a
    /// non-zero `result` or omits the id so the runner does not try to
    /// proceed against a phantom session.
    async fn upload_create(&self) -> Result<u64, ProviderError> {
        let url = format!("{}/upload_create", self.api_base());
        let auth = self.auth_header().await?;
        let resp: PCloudUploadCreateResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        if pcloud_is_throttle_result(resp.result) {
            return Err(pcloud_throttle_error(
                "upload_create",
                resp.error.as_deref(),
            ));
        }
        if resp.result != 0 {
            return Err(ProviderError::ServerError(sanitize_api_error(
                &resp
                    .error
                    .unwrap_or_else(|| format!("upload_create result {}", resp.result)),
            )));
        }
        resp.uploadid.ok_or_else(|| {
            ProviderError::Other("pCloud upload_create returned no uploadid".to_string())
        })
    }
}

impl PCloudProvider {
    fn apply_user_response(&mut self, body: &serde_json::Value) {
        if let Some(email) = body["email"].as_str() {
            self.account_email = Some(email.to_string());
        }
        self.account_id = body["userid"].as_u64().or_else(|| {
            body["userid"]
                .as_str()
                .and_then(|userid| userid.parse().ok())
        });
    }

    fn resume_account(&self) -> Option<String> {
        self.sync_namespace_identity()
            .or_else(|| self.account_email.clone())
    }
}

#[async_trait]
impl StorageProvider for PCloudProvider {
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        self.oauth_manager
            .sync_owner_identity(&self.oauth_config())
            .map(Some)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    /// A delete moves to pCloud's trash, and an OAuth login cannot empty it
    /// (see [`trash_refused_to_oauth`]): a benchmark or a cleanup says the
    /// folder stays there instead of reporting a failed purge (#368).
    fn trash_left_unpurged(&self) -> Option<&'static str> {
        Some(PCLOUD_TRASH_NOT_PURGED)
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::PCloud
    }

    fn display_name(&self) -> String {
        format!("pCloud ({})", self.config.region.to_uppercase())
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        let account_id = self.account_id?;
        self.connected
            .then(|| serde_json::json!(["pcloud", account_id.to_string()]).to_string())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        let token = self.access_token().await?;
        let body = match self.user_info(&token).await {
            // A token works on the host that issued it alone, and the region
            // of one stored or exported before it was kept with the token may
            // be another account's. The other host knows its own tokens.
            Err(refused @ ProviderError::AuthenticationFailed(_)) => {
                let other = if self.config.region == "eu" {
                    "us"
                } else {
                    "eu"
                };
                let known = std::mem::replace(&mut self.config.region, other.to_string());
                match self.user_info(&token).await {
                    Ok(body) => body,
                    Err(_) => {
                        self.config.region = known;
                        return Err(refused);
                    }
                }
            }
            answer => answer?,
        };
        self.apply_user_response(&body);
        self.keep_region_with_token(&token);

        self.connected = true;
        self.current_path = "/".to_string();
        info!("Connected to pCloud ({})", self.config.region);
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        Ok(())
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let resolved = self.resolve_path(path);
        // PA-009: pCloud listfolder returns ALL items in a single response (no pagination needed).
        // The API does not support offset/limit parameters for listfolder.
        let url = format!(
            "{}/listfolder?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        Self::check_response(&resp)?;

        let metadata = resp
            .metadata
            .ok_or_else(|| ProviderError::ParseError("No metadata in response".to_string()))?;

        let contents = metadata.contents.unwrap_or_default();

        Ok(contents
            .into_iter()
            .map(|item| {
                let item_path = if resolved == "/" {
                    format!("/{}", item.name)
                } else {
                    format!("{}/{}", resolved, item.name)
                };

                RemoteEntry {
                    name: item.name,
                    path: item_path,
                    is_dir: item.isfolder,
                    size: item.size,
                    modified: item.modified,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    // PA-012: Populate MIME type from pCloud contenttype field
                    mime_type: item.contenttype,
                    metadata: Default::default(),
                }
            })
            .collect())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let new_path = self.resolve_path(path);

        // Verify folder exists
        let url = format!(
            "{}/listfolder?path={}&nofiles=1",
            self.api_base(),
            urlencoding::encode(&new_path)
        );

        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        Self::check_response(&resp)?;
        self.current_path = new_path;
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
        self.current_path = parent;
        Ok(())
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let auth = self.auth_header().await?;

        // Step 1: Get download link
        let url = format!(
            "{}/getfilelink?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let link_resp: PCloudFileLink = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if link_resp.result != 0 {
            return Err(ProviderError::TransferFailed(sanitize_api_error(
                &link_resp
                    .error
                    .unwrap_or_else(|| "Failed to get download link".to_string()),
            )));
        }

        let host = link_resp
            .hosts
            .and_then(|h| h.into_iter().next())
            .ok_or_else(|| ProviderError::TransferFailed("No download host".to_string()))?;
        let path = link_resp
            .path
            .ok_or_else(|| ProviderError::TransferFailed("No download path".to_string()))?;

        let download_url = self.content_url(&host, &path);

        // Step 2: Streaming download (no retry for data stream: only the link request is retried)
        let resp = self
            .client
            .get(&download_url)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        let resp = Self::content_response(resp).await?;

        use futures_util::StreamExt;

        let total_size = resp.content_length().unwrap_or(0);
        let mut stream = resp.bytes_stream();
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        let mut downloaded: u64 = 0;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;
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
        let auth = self.auth_header().await?;

        // Step 1: Get download link (same as download())
        let url = format!(
            "{}/getfilelink?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let link_resp: PCloudFileLink = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if link_resp.result != 0 {
            return Err(ProviderError::TransferFailed(sanitize_api_error(
                &link_resp
                    .error
                    .unwrap_or_else(|| "Failed to get download link".to_string()),
            )));
        }

        let host = link_resp
            .hosts
            .and_then(|h| h.into_iter().next())
            .ok_or_else(|| ProviderError::TransferFailed("No download host".to_string()))?;
        let path = link_resp
            .path
            .ok_or_else(|| ProviderError::TransferFailed("No download path".to_string()))?;

        let download_url = self.content_url(&host, &path);
        let account = self.resume_account();

        // Step 2: Resumable download (pCloud CDN URLs don't need auth)
        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "pcloud",
                self.api_base(),
                &super::atomic_write::ResumeSource::account(&self.profile_id, account.as_deref()),
                &resolved,
            ),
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
        let resolved = self.resolve_path(remote_path);
        let auth = self.auth_header().await?;

        // Step 1: Get download link
        let url = format!(
            "{}/getfilelink?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let link_resp: PCloudFileLink = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if link_resp.result != 0 {
            return Err(ProviderError::TransferFailed(sanitize_api_error(
                &link_resp
                    .error
                    .unwrap_or_else(|| "Failed to get download link".to_string()),
            )));
        }

        let host = link_resp
            .hosts
            .and_then(|h| h.into_iter().next())
            .ok_or_else(|| ProviderError::TransferFailed("No download host".to_string()))?;
        let path = link_resp
            .path
            .ok_or_else(|| ProviderError::TransferFailed("No download path".to_string()))?;

        let download_url = self.content_url(&host, &path);

        // Step 2: Download
        let resp = self
            .client
            .get(&download_url)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        let resp = Self::content_response(resp).await?;

        // H2: Size-limited download to prevent OOM on large files
        super::response_bytes_with_limit(resp, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let (dir_path, file_name) = match resolved.rfind('/') {
            Some(pos) if pos > 0 => (&resolved[..pos], &resolved[pos + 1..]),
            _ => ("/", resolved.trim_start_matches('/')),
        };

        // pCloud uploadfile requires access_token as a form field (not Authorization header)
        let token = self.access_token().await?;

        // PA-005: Get file size for progress tracking
        let file_metadata = tokio::fs::metadata(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let file_size = file_metadata.len();

        // Streaming upload: read file as a stream instead of loading into memory
        let file = tokio::fs::File::open(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        // The body being on the wire is not the upload being accepted: pCloud
        // reports failure in a JSON `result` inside an HTTP 200, read after
        // the last chunk has gone out. The streamed updates stop short of the
        // total, and 100 percent is reported below, once the acknowledgement
        // has been read (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::new(progress, file_size);
        let url = format!(
            "{}/uploadfile?path={}&filename={}&nopartial=1{}",
            self.api_base(),
            urlencoding::encode(dir_path),
            urlencoding::encode(file_name),
            super::local_modified(local_path)
                .map(|date| format!("&mtime={}", date.timestamp()))
                .unwrap_or_default()
        );

        // The handle stays the one opened here. A retry must not reopen
        // local_path: a replacement could send a different file. try_clone
        // shares the kernel offset, so a 429 retry would seek while the
        // refused body can still be reading. The shared cursor waits for
        // that read to leave, then rewinds. A refused connection never read
        // the body. Any other response, a timeout, or a failure after the
        // body starts returns at once.
        let cursor = super::upload_cursor::SharedUploadCursor::from_tokio(file).await;
        let reporter = &progress;
        let cursor = &cursor;
        let client = &self.client;
        let url = &url;
        let token = &token;
        let resp = Self::send_upload_after_connect_failure(
            || {
                let cursor = cursor.clone();
                async move {
                    let body = cursor
                        .attempt_body(reporter, file_size)
                        .await
                        .map_err(ProviderError::IoError)?;
                    let form = reqwest::multipart::Form::new()
                        .text("access_token", token.clone())
                        .part(
                            "file",
                            reqwest::multipart::Part::stream_with_length(body, file_size)
                                .file_name(file_name.to_string()),
                        );
                    Ok(client.post(url).multipart(form))
                }
            },
            &HttpRetryConfig::default(),
        )
        .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "Upload failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )));
        }

        // PA-008: Check pCloud JSON result field: pCloud returns result:0 for success
        let upload_resp: PCloudUploadResponse = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if upload_resp.result != 0 {
            let msg = upload_resp
                .error
                .unwrap_or_else(|| format!("Upload error code: {}", upload_resp.result));
            return Err(ProviderError::TransferFailed(sanitize_api_error(&msg)));
        }

        // PA-005: the upload is acknowledged
        progress.complete();

        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/createfolder?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        Self::check_response(&resp)?;
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let auth = self.auth_header().await?;

        // PA-007: Try deletefile first; if it fails, fall back to deletefolder
        let url = format!(
            "{}/deletefile?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if resp.result == 0 {
            return Ok(());
        }

        // Fall back to deletefolder for directory paths
        let url = format!(
            "{}/deletefolder?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        Self::check_response(&resp)?;
        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: `deletefolder` is pCloud's own
        // non-recursive delete, refused on the server with result 2006 for a
        // folder that holds anything; `deletefolderrecursive` stays with
        // `rmdir_recursive`.
        self.delete_folder_call("deletefolder", path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.delete_folder_call("deletefolderrecursive", path).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // pCloud trash listing carries fileid OR folderid in metadata, and
        // the inherent `permanent_delete_from_trash(id, is_folder)` builds a
        // `trash_clear?fileid=X` URL. Folder purge works as expected via
        // `trash_clear?folderid=X`, but pCloud's API silently ignores the
        // unknown `fileid` query parameter on `trash_clear` and falls
        // through to "Log in required" (error 1000): there is no documented
        // single-file purge endpoint. So we only attempt the call when we
        // can resolve the trashed item to a folderid; for plain files in
        // trash we fall back to Ok(false) and let pCloud's 30-day auto
        // retention reclaim the space. Benchmark cleanup is unaffected
        // because the test root is a folder.
        let basename = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(path);
        if basename.is_empty() {
            return Ok(false);
        }
        let trashed = self.list_trash().await?;
        let target = trashed.iter().find(|e| e.name == basename).and_then(|e| {
            // Prefer folderid: that path actually works against trash_clear.
            e.metadata.get("folderid").map(|fid| (fid.clone(), true))
        });
        match target {
            Some((id, is_folder)) => {
                self.permanent_delete_from_trash(&id, is_folder).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// `renamefile` with `topath` overwrites a file already there (found
    /// live on 2026-09-26), so the destination is looked up first and a
    /// taken one refused; `renamefolder` refuses on its own (2004). The call
    /// is chosen by the source's type: a file error used to be replaced by
    /// the error of the folder call tried after it.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);
        if from_resolved == to_resolved {
            return Ok(());
        }
        let source = self.stat(&from_resolved).await?;
        super::refuse_occupied_destination(self, &from_resolved, &to_resolved).await?;
        self.rename_on_server(&from_resolved, &to_resolved, source.is_dir)
            .await
    }

    /// `renamefile` onto an existing file puts the new one in its place in
    /// one call, which is what a replace asks for. A folder cannot be put in
    /// place of another that way (`renamefolder` refuses), and a file never
    /// in place of a folder.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);
        if from_resolved == to_resolved {
            return Ok(());
        }
        let source = self.stat(&from_resolved).await?;
        match self.stat(&to_resolved).await {
            Ok(occupant) => super::refuse_replace_across_types(to, source.is_dir, occupant.is_dir)?,
            Err(ProviderError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        self.rename_on_server(&from_resolved, &to_resolved, source.is_dir)
            .await
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let resolved = self.resolve_path(path);
        let auth = self.auth_header().await?;

        // PA-006: Try stat first (works for both files and folders in pCloud API)
        let url = format!(
            "{}/stat?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let resp: PCloudResponse = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        // PA-006: If stat fails, fall back to listfolder to get folder metadata.
        // Only when stat says the path is absent (see classify_pcloud_result:
        // 2002, 2005, 2009, 2010, and "File or folder not found."): any other
        // refusal (an internal error, a throttle inside HTTP 200) says nothing
        // about the path, and the listfolder that followed answered 2005 for a
        // file, so the look before a rename read a taken name as free.
        if resp.result != 0
            && !matches!(
                classify_pcloud_result(resp.result, resp.error.as_deref()),
                Some(ProviderError::NotFound(_))
            )
        {
            Self::check_response(&resp)?;
        }
        if resp.result != 0 {
            let meta = self
                .folder_answer(&resolved, &auth)
                .await?
                .metadata
                .ok_or_else(|| ProviderError::ParseError("No metadata".to_string()))?;

            return Ok(RemoteEntry {
                name: meta.name,
                path: resolved,
                is_dir: true,
                size: meta.size,
                modified: meta.modified,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: None,
                metadata: Default::default(),
            });
        }

        let meta = resp
            .metadata
            .ok_or_else(|| ProviderError::ParseError("No metadata".to_string()))?;

        Ok(RemoteEntry {
            name: meta.name,
            path: resolved,
            is_dir: meta.isfolder,
            size: meta.size,
            modified: meta.modified,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            // PA-012: Populate MIME type from pCloud contenttype field
            mime_type: meta.contenttype,
            metadata: Default::default(),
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
            "pCloud ({}) - {}",
            self.config.region.to_uppercase(),
            self.api_base()
        ))
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let url = format!("{}/userinfo", self.api_base());
        let auth = self.auth_header().await?;
        let info: PCloudUserInfo = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        let total = info.quota.unwrap_or(0);
        let used = info.usedquota.unwrap_or(0);

        Ok(StorageInfo {
            total,
            used,
            free: total.saturating_sub(used),
            versioning_bytes: None,
        })
    }

    fn supports_share_links(&self) -> bool {
        true
    }

    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: true,
            supports_password: true,
            supports_permissions: false,
            available_permissions: vec![],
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
        let asked = super::AskedShareLink::of(&options)?;
        // pCloud answers a file that has a link with that one: restrictions
        // are for a new link only. Every link of the account is noted: only
        // one that was not there is this request's to remove.
        let mut before = Vec::new();
        if !asked.is_plain() {
            let links = self.public_links().await?;
            before.extend(links.iter().map(|link| link.linkid));
            if let Some(link) = self.links_on(links, &resolved).await?.into_iter().next() {
                let stated = stated_link(link.haspassword, link.expires.as_deref());
                if let Some(refusal) = stated.cannot_serve(&asked, "pCloud") {
                    return Err(refusal);
                }
                return Ok(ShareLinkResult {
                    url: link
                        .link
                        .ok_or_else(|| ProviderError::Other("No link in response".to_string()))?,
                    password: None,
                    expires_at: stated.expiry(),
                });
            }
        }

        // pCloud API: getfilepublink with optional expire, linkpassword (Premium)
        let mut url = format!(
            "{}/getfilepublink?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );
        if let Some(deadline) = asked.deadline {
            url.push_str(&format!(
                "&expire={}",
                urlencoding::encode(&deadline.format("%Y-%m-%dT%H:%M:%S+0000").to_string())
            ));
        }
        if let Some(pw) = options.sent_password() {
            url.push_str(&format!("&linkpassword={}", urlencoding::encode(pw)));
        }

        let auth = self.auth_header().await?;
        let resp: PCloudPubLink = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            // Also for a timeout: the link may exist. The URL has the password.
            .map_err(|e| {
                ProviderError::ParseError(format!(
                    "pCloud's answer to a share link request cannot be read, so check the file's links there: {}",
                    e.without_url()
                ))
            })?;

        if resp.result != 0 {
            let refusal = resp
                .error
                .unwrap_or_else(|| "Failed to create link".to_string());
            return Err(ProviderError::Other(sanitize_api_error(
                &super::share_link_refusal_text(&refusal, &options),
            )));
        }

        let mut stated = stated_link(resp.haspassword, resp.expires.as_deref());
        let unsaid = if asked.is_plain() {
            stated.expires_at.is_none()
        } else {
            stated.lacks(&asked).is_some()
        };
        if resp.link.is_some() && unsaid {
            // The expiry is documented for the list, not for this answer.
            let listed = self.public_links().await.unwrap_or_default();
            if let Some(link) = listed.iter().find(|link| Some(link.linkid) == resp.linkid) {
                stated = stated_link(link.haspassword, link.expires.as_deref());
            }
        }
        if asked.is_plain() {
            // It may be a link the file already had.
            if let Some(refusal) = stated.in_the_way(&asked, "pCloud") {
                return Err(refusal);
            }
        }
        // A link the file had and the check above did not find.
        if resp.linkid.is_some_and(|id| before.contains(&id)) {
            if let Some(refusal) = stated.cannot_serve(&asked, "pCloud") {
                return Err(refusal);
            }
        }
        match (resp.link, stated.lacks(&asked)) {
            (Some(url), None) => Ok(ShareLinkResult {
                url,
                password: None,
                expires_at: stated.expiry(),
            }),
            (None, _) if asked.is_plain() => {
                Err(ProviderError::Other("No link in response".to_string()))
            }
            (url, lacking) => {
                let lacking = lacking.filter(|_| url.is_some()).unwrap_or("an address");
                let removed = match resp.linkid.filter(|id| !before.contains(id)) {
                    Some(link_id) => self.delete_publink(link_id).await,
                    None => Err(ProviderError::NotFound("no new link id".to_string())),
                };
                Err(super::shared_file_link_refused("pCloud", lacking, removed))
            }
        }
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        let resolved = self.resolve_path(path);
        let links = self.public_links_of(&resolved).await?;
        Ok(links
            .into_iter()
            .map(|entry| ShareLinkInfo {
                id: entry.linkid.to_string(),
                url: entry.link.unwrap_or_default(),
                created_at: entry.created,
                expires_at: stated_link(entry.haspassword, entry.expires.as_deref()).expiry(),
                password_protected: entry.haspassword,
                permissions: None,
            })
            .collect())
    }

    async fn remove_share_link(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        // PA-001 (CRITICAL): pCloud deletepublink requires `linkid`, not path.
        let link_id = self
            .public_links_of(&resolved)
            .await?
            .first()
            .map(|link| link.linkid)
            .ok_or_else(|| {
                ProviderError::NotFound(format!("No public link found for path: {}", resolved))
            })?;
        self.delete_publink(link_id).await
    }

    async fn remove_share_link_by_id(
        &mut self,
        _path: &str,
        link_id: &str,
    ) -> Result<(), ProviderError> {
        // `list_share_links` hands out the numeric `linkid` as the id.
        let link_id: u64 = link_id
            .parse()
            .map_err(|_| ProviderError::InvalidPath(format!("Not a pCloud link id: {link_id}")))?;
        self.delete_publink(link_id).await
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real `copyfile` / `copyfolder` implementation lives
        // on `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);
        let auth = self.auth_header().await?;

        if self.stat(from).await?.is_dir {
            // `copyfolder` copies INTO the target folder, addressed by id (the
            // path form answered 2208 even for a folder just created, live
            // 2026-11-27). The copy is staged in a hidden folder next to the
            // destination and published with one `renamefolder`, so `to`
            // exists only once everything is in place: another client cannot
            // write into it while the copy runs, a name taken in the
            // meantime is refused by the rename itself (2004, never merged),
            // and cleanup removes only the staging folder, by id, so it can
            // never touch `to` or anything else this call did not write. A
            // failed copy always cleans the staging folder, but a publish
            // whose outcome is uncertain never does: the rename may have
            // committed, and then the staging folder IS `to`.
            let from_root = from_resolved.trim_end_matches('/');
            let to_root = to_resolved.trim_end_matches('/');
            if to_root == from_root || to_root.starts_with(&format!("{from_root}/")) {
                return Err(ProviderError::InvalidPath(format!(
                    "cannot copy the folder {from} into itself ({to})"
                )));
            }
            match self.stat(to).await {
                Ok(_) => {
                    return Err(ProviderError::AlreadyExists(format!(
                        "{to}: copying a folder into it would merge the two, nothing was copied"
                    )))
                }
                Err(ProviderError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
            let from_id = self.folder_id(from_root).await?;
            let (to_parent, _) = to_root.rsplit_once('/').unwrap_or(("", to_root));
            let suffix = uuid::Uuid::new_v4().simple().to_string();
            let staging_path = format!("{to_parent}/.aeroftp-copy-{}", &suffix[..16]);
            super::copy_stop::stop_if_requested()?;
            let staging_id = self.create_folder_returning_id(&staging_path).await?;
            let copy = async {
                super::copy_stop::stop_if_requested()?;
                let url = format!(
                    "{}/copyfolder?folderid={}&tofolderid={}&copycontentonly=1&noover=1",
                    self.api_base(),
                    from_id,
                    staging_id
                );
                let resp: PCloudResponse = self
                    .get_after_refusal(&url, &auth)
                    .await?
                    .json()
                    .await
                    .map_http_err(|e| {
                        ProviderError::ParseError(sanitize_api_error(&e.to_string()))
                    })?;
                Self::check_response(&resp)
            }
            .await;
            if matches!(copy, Err(ProviderError::Cancelled)) {
                let removed = super::copy_stop::finish_anyway(
                    self.delete_folder_by_id("deletefolderrecursive", staging_id),
                )
                .await;
                return Err(match removed {
                    Ok(()) => ProviderError::Cancelled,
                    Err(_) => ProviderError::PartialCopy(format!(
                        "The copy was stopped, but removing its unfinished folder at \
                         '{staging_path}' failed: it may remain"
                    )),
                });
            }
            if let Err(error) = copy {
                // copyfolder does not move the staging folder, so staging_id
                // still names our own folder even when the copy's outcome is
                // uncertain: removing it is always right.
                return Err(self
                    .remove_staging_or_note(staging_id, &staging_path, error)
                    .await);
            }
            // The copy is made: a Stop does not keep it from getting its name.
            return match super::copy_stop::finish_anyway(
                self.rename_folder_by_id(staging_id, to_root),
            )
            .await
            {
                Ok(()) => Ok(()),
                Err(PublishError::Refused(error)) => Err(self
                    .remove_staging_or_note(staging_id, &staging_path, error)
                    .await),
                Err(PublishError::Uncertain(error)) => {
                    Err(uncertain_publish_error(error, to_root, &staging_path))
                }
            };
        }

        let url = format!(
            "{}/copyfile?path={}&topath={}",
            self.api_base(),
            urlencoding::encode(&from_resolved),
            urlencoding::encode(&to_resolved)
        );
        super::copy_stop::stop_if_requested()?;
        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&resp)
    }

    fn supports_thumbnails(&self) -> bool {
        true
    }

    async fn get_thumbnail(&mut self, path: &str) -> Result<String, ProviderError> {
        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/getthumblink?path={}&size=256x256",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let auth = self.auth_header().await?;
        let resp: PCloudThumbLink = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if resp.result != 0 {
            return Err(ProviderError::NotFound(sanitize_api_error(
                &resp
                    .error
                    .unwrap_or_else(|| "No thumbnail available".to_string()),
            )));
        }

        let host = resp
            .hosts
            .and_then(|h| h.into_iter().next())
            .ok_or_else(|| ProviderError::Other("No thumbnail host".to_string()))?;
        let thumb_path = resp
            .path
            .ok_or_else(|| ProviderError::Other("No thumbnail path".to_string()))?;

        // Fetch thumbnail bytes and encode as base64 data URI
        let thumb_url = self.content_url(&host, &thumb_path);
        let resp = self
            .client
            .get(&thumb_url)
            .send()
            .await
            .map_http_err(|e| ProviderError::NetworkError(e.to_string()))?;
        let bytes = Self::content_response(resp)
            .await?
            .bytes()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        Ok(format!("data:image/jpeg;base64,{}", BASE64.encode(&bytes)))
    }

    /// No versions: pCloud answers `listrevisions` with `1000 "Log in
    /// required."` to an OAuth access token, the only way AeroFTP signs in,
    /// the same refusal as its trash endpoints ([`PCLOUD_RESULT_LOGIN_REQUIRED`]).
    /// Measured live on 2026-11-16 twice, with the token in the `access_token`
    /// query parameter and with an `Authorization: Bearer` header (as rclone
    /// sends it), each between a successful upload and a successful delete on
    /// the same token. rclone never calls `listrevisions`. A gate that said yes
    /// would only open a dialog that fails.
    fn supports_versions(&self) -> bool {
        false
    }

    fn supports_checksum(&self) -> bool {
        true
    }

    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let resolved = self.resolve_path(path);
        let url = format!(
            "{}/checksumfile?path={}",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        #[derive(Debug, Deserialize)]
        struct ChecksumResponse {
            result: u32,
            #[serde(default)]
            error: Option<String>,
            sha256: Option<String>,
            sha1: Option<String>,
            md5: Option<String>,
        }

        let auth = self.auth_header().await?;
        let resp: ChecksumResponse = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if resp.result != 0 {
            return Err(ProviderError::Other(sanitize_api_error(
                &resp.error.unwrap_or_else(|| "Checksum failed".to_string()),
            )));
        }

        let mut checksums = HashMap::new();
        if let Some(v) = resp.sha256 {
            checksums.insert("sha256".to_string(), v);
        }
        if let Some(v) = resp.sha1 {
            checksums.insert("sha1".to_string(), v);
        }
        if let Some(v) = resp.md5 {
            checksums.insert("md5".to_string(), v);
        }
        Ok(checksums)
    }

    fn supports_remote_upload(&self) -> bool {
        true
    }

    async fn remote_upload(&mut self, url: &str, dest_path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(dest_path);
        // PA-003: pCloud's `downloadfile` is the correct endpoint for server-side URL fetch.
        // Despite the name, this tells pCloud's server to download a file FROM the given URL
        // and save it to the user's account. This is NOT the same as client-side download.
        let api_url = format!(
            "{}/downloadfile?url={}&path={}",
            self.api_base(),
            urlencoding::encode(url),
            urlencoding::encode(&resolved)
        );

        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_after_refusal(&api_url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        Self::check_response(&resp)?;
        info!("Remote upload from {} to {}", url, dest_path);
        Ok(())
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let resolved = self.resolve_path(path);
        // Use recursive listfolder and filter client-side
        // PA-009: pCloud returns all items in a single recursive response (no pagination)
        let url = format!(
            "{}/listfolder?path={}&recursive=1",
            self.api_base(),
            urlencoding::encode(&resolved)
        );

        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_with_retry(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        Self::check_response(&resp)?;

        let metadata = resp
            .metadata
            .ok_or_else(|| ProviderError::ParseError("No metadata".to_string()))?;

        let mut results = Vec::new();
        self.collect_matching(&metadata, &resolved, pattern, &mut results);
        Ok(results)
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: PCLOUD_MULTIPART_THRESHOLD,
            multipart_part_size: PCLOUD_MULTIPART_PART_SIZE,
            // One slot chains the parts in order. With two, the graph may
            // dispatch any ready part and `upload_write` answers 2068: 4 failed
            // attempts in 8 uploads of 10 parts, against none in 24 chained.
            multipart_max_parallel: 1,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        }
    }

    // Shaped-graph multipart trait wiring (S3-T01).
    //
    // pCloud's chunked upload protocol maps onto the multipart trait as:
    //   1. `upload_create` → returns `uploadid` (u64). The trait handle
    //      encodes it alongside the resolved `folderid` of the destination
    //      parent + `name` + `total` + `part` so subsequent calls don't
    //      need to re-resolve the path.
    //   2. `upload_write?uploadid=N&uploadoffset=M` PUT with the raw chunk
    //      body. Offsets are handle-derived. Parts out of order on one
    //      uploadid return result 2068, so the hints advertise one chunk
    //      slot and the executor remains LockedSingle.
    //   3. `upload_save?uploadid=N&folderid=Y&name=Z` finalises the staged
    //      bytes at the destination. A stable fileid does not establish
    //      replay safety: overwrites can retain that ID while adding revisions.
    //      Without a documented replay guarantee, an ambiguous 5xx is returned
    //      for reconciliation instead of repeating this write.
    //   4. `upload_delete?uploadid=N` best-effort cancel. pCloud GCs stale
    //      sessions after a few days, so the abort never re-raises.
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
                "pCloud multipart upload requires non-zero total_size".to_string(),
            ));
        }

        let resolved = self.resolve_path(remote_path);
        let (dir_path, file_name) = match resolved.rfind('/') {
            Some(0) => ("/".to_string(), resolved[1..].to_string()),
            Some(pos) => (resolved[..pos].to_string(), resolved[pos + 1..].to_string()),
            None => ("/".to_string(), resolved.clone()),
        };
        if file_name.is_empty() {
            return Err(ProviderError::Other(format!(
                "pCloud multipart: cannot resolve file name from path '{}'",
                remote_path
            )));
        }

        let folderid = self.resolve_or_create_folder_id(&dir_path).await?;
        let uploadid = self.upload_create().await?;

        let meta = PCloudMultipartMeta {
            uploadid,
            folderid,
            name: file_name,
            total: total_size,
            part: pcloud_runner_part_size(total_size),
            mtime: local_source_path
                .and_then(super::local_modified)
                .map(|date| date.timestamp()),
        };
        Ok(MultipartHandle {
            upload_id: meta.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    // DAG-P2-05: pCloud upload_write is a single send with a known length and no
    // whole-part hashing, so stream the part body one bounded window at a time
    // instead of buffering the whole part in memory.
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
                "pCloud upload_part requires 1-based part_number".to_string(),
            ));
        }
        let part_len = body.len();
        if part_len == 0 {
            return Err(ProviderError::Other(
                "pCloud upload_part received empty data".to_string(),
            ));
        }
        let meta = PCloudMultipartMeta::decode(&handle.upload_id)?;
        let offset = (part_number as u64 - 1) * meta.part;
        let end = offset
            .checked_add(part_len)
            .ok_or_else(|| ProviderError::Other("pCloud part offset overflow".to_string()))?;
        if end > meta.total {
            return Err(ProviderError::Other(format!(
                "pCloud part {} exceeds declared total: offset {} + len {} > total {}",
                part_number, offset, part_len, meta.total
            )));
        }

        // Contract: `uploadid` + immutable handle-derived `uploadoffset`.
        // Live DAG-P1-05C tried adding `uploadsize=data.len()`; concurrent
        // writes still returned 2068, so the unverified parameter is not sent
        // (baton: no blind add).
        let url = format!(
            "{}/upload_write?uploadid={}&uploadoffset={}",
            self.api_base(),
            meta.uploadid,
            offset
        );
        let auth = self.auth_header().await?;

        let resp = self
            .client
            .put(&url)
            .header(reqwest::header::AUTHORIZATION, auth)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            // DAG-P2-05: explicit length so the streamed body is fixed-length,
            // never chunked.
            .header(reqwest::header::CONTENT_LENGTH, part_len.to_string())
            .body(body.into_reqwest_body())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "pCloud upload_write part {} failed (HTTP {}): {}",
                part_number,
                status,
                sanitize_api_error(&text)
            )));
        }

        // pCloud `upload_write` returns `{result:0}` on success, no per-part
        // ETag. The committing `upload_save` ties the parts together by
        // uploadid, so the receipt body can stay empty.
        let parsed: PCloudUploadResponse = resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        if pcloud_is_throttle_result(parsed.result) {
            return Err(pcloud_throttle_error(
                &format!("upload_write part {part_number}"),
                parsed.error.as_deref(),
            ));
        }
        if parsed.result != 0 {
            return Err(ProviderError::TransferFailed(format!(
                "pCloud upload_write part {} returned result {}: {}",
                part_number,
                parsed.result,
                sanitize_api_error(&parsed.error.unwrap_or_default())
            )));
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
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let meta = PCloudMultipartMeta::decode(&handle.upload_id)?;
        let expected = meta.total.div_ceil(meta.part).max(1) as usize;
        if parts.len() != expected {
            return Err(ProviderError::TransferFailed(format!(
                "pCloud complete: expected {} parts, runner committed {}",
                expected,
                parts.len()
            )));
        }

        let url = format!(
            "{}/upload_save?uploadid={}&folderid={}&name={}{}",
            self.api_base(),
            meta.uploadid,
            meta.folderid,
            urlencoding::encode(&meta.name),
            meta.mtime
                .map(|mtime| format!("&mtime={mtime}"))
                .unwrap_or_default()
        );
        let auth = self.auth_header().await?;
        let resp: PCloudResponse = self
            .get_after_refusal(&url, &auth)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;
        Self::check_response(&resp)?;
        Ok(())
    }

    async fn abort_multipart_upload(
        &mut self,
        handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        let meta = PCloudMultipartMeta::decode(&handle.upload_id)?;
        // Best-effort: if `upload_delete` fails we let the server GC the
        // session. Re-raising would mask the original transfer error.
        let url = format!(
            "{}/upload_delete?uploadid={}",
            self.api_base(),
            meta.uploadid
        );
        if let Ok(auth) = self.auth_header().await {
            let _ = self
                .client
                .get(&url)
                .header("Authorization", &auth)
                .send()
                .await;
        }
        Ok(())
    }
}

// =============================================================================
// pCloud Trash Management
// =============================================================================

// pCloud trash: uses same PCloudResponse structure (metadata.contents)
// See docs/dev/guides/pCloud/15-trash.md

/// pCloud simple response (result + error)
#[derive(Debug, Deserialize)]
struct PCloudSimpleResponse {
    result: u32,
    #[serde(default)]
    error: Option<String>,
}

impl PCloudProvider {
    /// List items in the pCloud trash/recycle bin.
    /// API: GET trash_list?access_token=TOKEN: returns metadata.contents[]
    /// Note: pCloud trash/revisions endpoints reject Bearer header: must use query param auth.
    pub async fn list_trash(&self) -> Result<Vec<RemoteEntry>, ProviderError> {
        let url = format!("{}/trash_list?recursive=1", self.api_base());
        let resp: PCloudResponse = self
            .get_with_token_param(&url)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if resp.result == PCLOUD_RESULT_LOGIN_REQUIRED {
            return Err(trash_refused_to_oauth());
        }
        Self::check_response(&resp)?;

        let metadata = resp.metadata.ok_or_else(|| {
            ProviderError::ParseError("No metadata in trash response".to_string())
        })?;

        let contents = metadata.contents.unwrap_or_default();
        let entries = contents
            .iter()
            .filter(|m| !m.isfolder || m.fileid.is_some() || m.folderid.is_some())
            .map(|m| {
                let name = m.name.clone();
                let path = m.path.clone().unwrap_or_else(|| format!("/{}", name));
                RemoteEntry {
                    name,
                    path,
                    is_dir: m.isfolder,
                    size: m.size,
                    modified: m.modified.clone(),
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: m.contenttype.clone(),
                    metadata: {
                        let mut meta = HashMap::new();
                        if let Some(fid) = m.fileid {
                            meta.insert("fileid".to_string(), fid.to_string());
                        }
                        if let Some(fid) = m.folderid {
                            meta.insert("folderid".to_string(), fid.to_string());
                        }
                        meta
                    },
                }
            })
            .collect();

        Ok(entries)
    }

    /// Restore a file or folder from the pCloud trash.
    /// `id` is the fileid or folderid from the trash listing metadata.
    pub async fn restore_from_trash(&self, id: &str, is_folder: bool) -> Result<(), ProviderError> {
        let param = if is_folder { "folderid" } else { "fileid" };
        let url = format!("{}/trash_restore?{}={}", self.api_base(), param, id);
        let resp: PCloudSimpleResponse = self
            .get_after_refusal_with_token_param(&url)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if resp.result == PCLOUD_RESULT_LOGIN_REQUIRED {
            return Err(trash_refused_to_oauth());
        }
        if let Some(e) = classify_pcloud_result(
            resp.result,
            resp.error
                .as_deref()
                .or(Some("Failed to restore from trash")),
        ) {
            return Err(e);
        }
        info!("pCloud: restored item {} from trash", id);
        Ok(())
    }

    /// Empty the entire pCloud trash/recycle bin.
    pub async fn empty_trash(&self) -> Result<(), ProviderError> {
        let url = format!("{}/trash_clear", self.api_base());
        let resp: PCloudSimpleResponse = self
            .get_after_refusal_with_token_param(&url)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if resp.result == PCLOUD_RESULT_LOGIN_REQUIRED {
            return Err(trash_refused_to_oauth());
        }
        if let Some(e) = classify_pcloud_result(
            resp.result,
            resp.error.as_deref().or(Some("Failed to empty trash")),
        ) {
            return Err(e);
        }
        info!("pCloud: trash emptied");
        Ok(())
    }

    /// Permanently delete a single item from trash.
    /// API: trash_clear?fileid=X or folderid=X
    pub async fn permanent_delete_from_trash(
        &self,
        id: &str,
        is_folder: bool,
    ) -> Result<(), ProviderError> {
        let param = if is_folder { "folderid" } else { "fileid" };
        let url = format!("{}/trash_clear?{}={}", self.api_base(), param, id);
        let resp: PCloudSimpleResponse = self
            .get_after_refusal_with_token_param(&url)
            .await?
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(sanitize_api_error(&e.to_string())))?;

        if resp.result == PCLOUD_RESULT_LOGIN_REQUIRED {
            return Err(trash_refused_to_oauth());
        }
        if let Some(e) = classify_pcloud_result(
            resp.result,
            resp.error
                .as_deref()
                .or(Some("Failed to permanently delete")),
        ) {
            return Err(e);
        }
        info!("pCloud: permanently deleted item {} from trash", id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates_read_as_iso_like_every_other_provider() {
        let read = |date: &str| {
            let json = format!(r#"{{"name":"a","modified":{date}}}"#);
            serde_json::from_str::<PCloudMetadata>(&json)
                .unwrap()
                .modified
        };
        assert_eq!(
            read(r#""Sat, 31 Oct 2026 07:18:16 +0000""#).as_deref(),
            Some("2026-10-31T07:18:16Z")
        );
        assert_eq!(read(r#""not a date""#).as_deref(), Some("not a date"));
        let missing: PCloudMetadata = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        assert_eq!(missing.modified, None);

        const DATE: &str = r#""modified":"Sat, 31 Oct 2026 07:18:16 +0000""#;
        let link: PCloudPubLinkEntry =
            serde_json::from_str(&format!(r#"{{"linkid":1,{DATE}}}"#)).unwrap();
        assert_eq!(link.modified.as_deref(), Some("2026-10-31T07:18:16Z"));
    }

    use super::*;

    #[tokio::test]
    async fn a_folder_create_committed_before_503_is_sent_once() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let created = Arc::new(AtomicUsize::new(0));
        let seen = created.clone();
        let app = axum::Router::new().route(
            "/createfolder",
            axum::routing::get(move || {
                let ordinal = seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    if ordinal == 0 {
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            r#"{"result":5000}"#,
                        )
                    } else {
                        (axum::http::StatusCode::OK, r#"{"result":0}"#)
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = fixture_connected();
        p.api_base_override = Some(format!("http://{addr}"));
        let outcome = p.mkdir("/new").await;
        server.abort();
        assert!(
            matches!(&outcome, Err(ProviderError::ServerError(message)) if message.contains("may have completed")),
            "{outcome:?}"
        );
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "a GET RPC can commit a create too"
        );
    }

    #[test]
    fn a_pcloud_region_names_the_same_host_for_the_connection_and_export() {
        for (hint, region, host) in [
            ("EU", "eu", "https://eapi.pcloud.com"),
            (" eu ", "eu", "https://eapi.pcloud.com"),
            ("us", "us", "https://api.pcloud.com"),
            ("unknown", "us", "https://api.pcloud.com"),
        ] {
            let p = PCloudProvider::new(PCloudConfig::new("app", "secret", hint));
            assert_eq!(p.config.api_base(), host, "{hint}");
            assert_eq!(p.region(), region, "{hint}");
        }
    }

    /// A backup from before the region was kept with the token can name the
    /// host of another account. The token connects on the one that knows it,
    /// and one that neither knows keeps the first answer.
    #[tokio::test]
    async fn a_token_refused_by_the_host_of_its_region_is_tried_on_the_other() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        const REFUSED: &str = r#"{"result":2094,"error":"first"}"#;
        const OTHER: &str = r#"{"result":2094,"error":"second"}"#;
        const KNOWN: &str = r#"{"result":0,"userid":7,"email":"a@example.test"}"#;
        for (region, answers, expected, calls) in [
            ("eu", [REFUSED, KNOWN], Ok("us"), 2),
            ("us", [REFUSED, KNOWN], Ok("eu"), 2),
            ("eu", [KNOWN, OTHER], Ok("eu"), 1),
            ("eu", [REFUSED, OTHER], Err("eu"), 2),
        ] {
            let seen = Arc::new(AtomicUsize::new(0));
            let asked = seen.clone();
            let app = axum::Router::new().route(
                "/userinfo",
                axum::routing::get(move || {
                    let answer = answers[asked.fetch_add(1, Ordering::SeqCst).min(1)];
                    async move { answer }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = PCloudProvider::new(PCloudConfig::new("client-id", "secret", region));
            p.api_base_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("token".into());
            let outcome = p.connect().await;
            server.abort();
            assert_eq!(seen.load(Ordering::SeqCst), calls, "{region}: {outcome:?}");
            match expected {
                Ok(host) => {
                    outcome.unwrap();
                    assert_eq!(p.config.region, host);
                    let known = match host {
                        "eu" => "https://eapi.pcloud.com",
                        _ => "https://api.pcloud.com",
                    };
                    assert_eq!(p.config.api_base(), known);
                    assert_eq!(p.account_id, Some(7));
                }
                Err(host) => {
                    assert!(
                        matches!(&outcome, Err(ProviderError::AuthenticationFailed(e)) if e.contains("first")),
                        "{outcome:?}"
                    );
                    assert_eq!(p.config.region, host);
                    assert!(!p.is_connected());
                }
            }
        }
    }

    /// A host that is down or throttling said nothing about the token: the
    /// other one is not asked, and the error is not a refused sign-in.
    #[tokio::test]
    async fn an_account_check_that_fails_for_now_is_not_tried_on_the_other_region() {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (status, body, refused) in [
            (StatusCode::BAD_REQUEST, "", false),
            (StatusCode::OK, r#"{"result":5000,"error":"later"}"#, false),
            (StatusCode::OK, r#"{"result":4006,"error":"slow"}"#, false),
            (StatusCode::UNAUTHORIZED, "", true),
            (StatusCode::OK, r#"{"result":1000,"error":"log in"}"#, true),
        ] {
            let seen = std::sync::Arc::new(AtomicUsize::new(0));
            let asked = seen.clone();
            let app = axum::Router::new().route(
                "/userinfo",
                axum::routing::get(move || {
                    asked.fetch_add(1, Ordering::SeqCst);
                    async move { (status, body) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = PCloudProvider::new(PCloudConfig::new("client-id", "secret", "eu"));
            p.api_base_override = Some(format!("http://{addr}"));
            p.test_access_token = Some("token".into());
            let error = p.connect().await.unwrap_err();
            server.abort();
            assert_eq!(
                matches!(error, ProviderError::AuthenticationFailed(_)),
                refused,
                "{status} {body}: {error:?}"
            );
            assert_eq!(
                seen.load(Ordering::SeqCst),
                if refused { 2 } else { 1 },
                "{status} {body}"
            );
            assert_eq!(p.region(), "eu", "{status} {body}");
        }
    }

    /// The region that accepted a token is kept with it, so an export or the
    /// next open does not name the host that refused it.
    #[test]
    fn the_region_that_accepts_a_token_is_kept_with_it() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::pcloud::tests::the_region_that_accepts_a_token_is_kept_with_it",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        use crate::providers::{oauth2::StoredTokens, OAuthProvider};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        CredentialStore::bootstrap_master_password("pcloud-kept-region").unwrap();
        CredentialStore::unlock_with_master("pcloud-kept-region", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let manager = OAuth2Manager::new();
        let tokens = StoredTokens {
            access_token: "token".into(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".into(),
            scopes: vec![],
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (profile, recorded, refusals, kept) in [
            ("wrong", Some("eu"), 1, "us"),
            ("absent", None, 0, "eu"),
            ("right", Some("eu"), 0, "eu"),
        ] {
            manager
                .store_authorization(
                    OAuthProvider::PCloud,
                    profile,
                    &tokens,
                    Some("app"),
                    recorded,
                )
                .unwrap();
            let config = OAuthConfig::pcloud("app", "secret", "eu").with_profile_id(profile);
            // A manager knows whose sign-in it is once it has read the token.
            let owner = |manager: &OAuth2Manager| {
                runtime.block_on(manager.get_valid_token(&config)).unwrap();
                manager.sync_owner_identity(&config).unwrap()
            };
            let before = owner(&manager);
            runtime.block_on(async {
                let seen = std::sync::Arc::new(AtomicUsize::new(0));
                let app = axum::Router::new().route(
                    "/userinfo",
                    axum::routing::get(move || {
                        let refused = seen.fetch_add(1, Ordering::SeqCst) < refusals;
                        async move {
                            if refused {
                                r#"{"result":2094,"error":"Invalid 'access_token' provided."}"#
                            } else {
                                r#"{"result":0,"userid":7}"#
                            }
                        }
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut p = PCloudProvider::new(PCloudConfig::new("app", "secret", "eu"))
                    .with_profile_id(profile);
                p.api_base_override = Some(format!("http://{addr}"));
                p.connect().await.unwrap();
                server.abort();
            });
            assert_eq!(
                manager
                    .token_region(OAuthProvider::PCloud, profile)
                    .unwrap()
                    .as_deref(),
                Some(kept),
                "{profile}"
            );
            let stored = manager.load_tokens(OAuthProvider::PCloud, profile).unwrap();
            assert_eq!(stored.access_token, "token", "{profile}");
            assert_eq!(
                manager
                    .token_client_id(OAuthProvider::PCloud, profile)
                    .unwrap()
                    .as_deref(),
                Some("app"),
                "{profile}"
            );
            assert_eq!(
                *owner(&OAuth2Manager::new()),
                *before,
                "the same sign-in: {profile}"
            );
        }
        CredentialStore::clear_cache();
    }

    fn test_provider() -> PCloudProvider {
        PCloudProvider::new(PCloudConfig::new("client-id", "client-secret", "eu"))
    }

    fn connect_account_for_test(provider: &mut PCloudProvider, account_id: u64) {
        provider.connected = true;
        provider.apply_user_response(&serde_json::json!({
            "userid": account_id,
            "email": "shared@example.test"
        }));
    }

    #[tokio::test]
    async fn pcloud_identity_uses_userid_and_resume_falls_back_to_email() {
        let mut provider = test_provider();
        assert!(provider.sync_namespace_identity().is_none());

        connect_account_for_test(&mut provider, 101);
        let stable = serde_json::json!(["pcloud", "101"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));
        assert!(!stable.contains("shared@example.test"));

        connect_account_for_test(&mut provider, 101);
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        provider.account_email = Some("renamed@example.test".to_string());
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));

        connect_account_for_test(&mut provider, 202);
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        provider.apply_user_response(&serde_json::json!({
            "email": "fallback@example.test"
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

    fn api_response(result: u32, error: Option<&str>) -> PCloudResponse {
        PCloudResponse {
            result,
            error: error.map(|s| s.to_string()),
            metadata: None,
        }
    }

    #[test]
    fn normalize_path_prepends_root_slash_and_trims_trailing() {
        assert_eq!(PCloudProvider::normalize_path(""), "/");
        assert_eq!(PCloudProvider::normalize_path("/"), "/");
        assert_eq!(PCloudProvider::normalize_path("foo"), "/foo");
        assert_eq!(PCloudProvider::normalize_path("/foo/"), "/foo");
        assert_eq!(PCloudProvider::normalize_path("/foo/bar/"), "/foo/bar");
    }

    #[test]
    fn resolve_path_joins_relative_against_current_path() {
        let mut p = test_provider();
        p.current_path = "/Docs".to_string();
        assert_eq!(p.resolve_path("/abs"), "/abs");
        assert_eq!(p.resolve_path("."), "/Docs");
        assert_eq!(p.resolve_path(""), "/Docs");
        assert_eq!(p.resolve_path("file.txt"), "/Docs/file.txt");

        // when current_path is root, don't duplicate leading slash
        let mut p2 = test_provider();
        p2.current_path = "/".to_string();
        assert_eq!(p2.resolve_path("child"), "/child");
    }

    #[test]
    fn check_response_succeeds_when_result_is_zero() {
        assert!(PCloudProvider::check_response(&api_response(0, None)).is_ok());
    }

    #[test]
    fn check_response_maps_result_codes_to_provider_errors() {
        assert!(matches!(
            PCloudProvider::check_response(&api_response(1000, Some("Log in required"))),
            Err(ProviderError::AuthenticationFailed(_))
        ));
        assert!(matches!(
            PCloudProvider::check_response(&api_response(2094, Some("Invalid access_token"))),
            Err(ProviderError::AuthenticationFailed(_))
        ));
        assert!(matches!(
            PCloudProvider::check_response(&api_response(2009, Some("File not found"))),
            Err(ProviderError::NotFound(_))
        ));
        // 2005 "Directory does not exist" is an absence, not a server fault: it
        // must map to NotFound so `exists()` returns Ok(false) for a missing file
        // in an existing folder (the AeroCrypt overlay bootstrap probe on pCloud).
        assert!(matches!(
            PCloudProvider::check_response(&api_response(2005, Some("Directory does not exist"))),
            Err(ProviderError::NotFound(_))
        ));
        assert!(matches!(
            PCloudProvider::check_response(&api_response(2010, Some("Invalid path"))),
            Err(ProviderError::NotFound(_))
        ));
        assert!(matches!(
            PCloudProvider::check_response(&api_response(2003, Some("Access denied"))),
            Err(ProviderError::PermissionDenied(_))
        ));
        assert!(matches!(
            PCloudProvider::check_response(&api_response(2004, Some("Already exists"))),
            Err(ProviderError::AlreadyExists(_))
        ));
        assert!(matches!(
            PCloudProvider::check_response(&api_response(9999, Some("Server hiccup"))),
            Err(ProviderError::ServerError(_))
        ));
        // 4006 throttle must surface as TransferFailed with a rate-limit phrase.
        let throttle =
            PCloudProvider::check_response(&api_response(4006, Some("Throttle limit reached")))
                .unwrap_err();
        assert!(matches!(throttle, ProviderError::TransferFailed(_)));
        let msg = throttle.to_string();
        assert!(msg.contains("rate limit"), "msg={msg}");
        assert!(msg.contains("4006"), "msg={msg}");
    }

    #[test]
    fn check_response_synthesizes_error_when_none_provided() {
        let err = PCloudProvider::check_response(&api_response(5000, None)).unwrap_err();
        assert!(format!("{}", err).contains("5000"));
    }

    #[test]
    fn result_4006_maps_to_typed_rate_limited() {
        let pe = pcloud_throttle_error("upload_write part 2", Some("Throttle limit reached"));
        let te = crate::transfer_dag::TransferError::from_provider(&pe);
        assert_eq!(te.kind, crate::transfer_dag::TransferErrorKind::RateLimited);
        assert!(te.is_congestion());
    }

    // ---- S3-T01 multipart trait wiring ----

    #[test]
    fn pcloud_multipart_meta_roundtrip_preserves_fields() {
        let meta = PCloudMultipartMeta {
            uploadid: 0xdead_beef_cafe_babe,
            folderid: 42,
            name: "file with spaces & symbols.bin".to_string(),
            total: 1024 * 1024 * 1024,
            part: 4 * 1024 * 1024,
            mtime: None,
        };
        let encoded = meta.encode();
        let decoded = PCloudMultipartMeta::decode(&encoded).expect("decode roundtrip");
        assert_eq!(meta, decoded);
    }

    #[test]
    fn pcloud_multipart_meta_decode_rejects_garbage() {
        let err = PCloudMultipartMeta::decode("not-json").unwrap_err();
        assert!(matches!(err, ProviderError::Other(_)));
    }

    #[test]
    fn pcloud_runner_part_size_clamps_and_never_returns_zero() {
        // Below threshold: part shrinks down to total so single chunk covers
        // the file exactly (no zero-byte tail, no oversize chunk).
        assert_eq!(pcloud_runner_part_size(1024), 1024);
        // total == part: one chunk of advertised size.
        assert_eq!(
            pcloud_runner_part_size(PCLOUD_MULTIPART_PART_SIZE),
            PCLOUD_MULTIPART_PART_SIZE
        );
        // total > part: caps at advertised size.
        assert_eq!(
            pcloud_runner_part_size(100 * 1024 * 1024 * 1024),
            PCLOUD_MULTIPART_PART_SIZE
        );
        // total == 0 must not produce a 0 part (degenerate guard against
        // division by zero in callers).
        assert_eq!(pcloud_runner_part_size(0), 1);
    }

    #[test]
    fn pcloud_transfer_hints_advertise_multipart() {
        let hints = test_provider().transfer_optimization_hints();
        assert!(hints.supports_multipart);
        assert_eq!(hints.multipart_threshold, PCLOUD_MULTIPART_THRESHOLD);
        assert_eq!(hints.multipart_part_size, PCLOUD_MULTIPART_PART_SIZE);
        // Requested 123: two slots send parts out of order and pCloud answers 2068.
        assert_eq!(hints.multipart_max_parallel, 1);
        // Requested 123: an ordinary file goes in one request, as with rclone.
        assert_eq!(hints.multipart_threshold, 4 * 1024 * 1024 * 1024);
        assert!(hints.supports_resume_download);
        assert!(hints.supports_resume_upload);
    }

    /// Requested 123, through the hints to the plan: a file below the threshold
    /// goes in one request, not in parts.
    #[test]
    fn a_file_below_the_threshold_is_planned_as_one_request() {
        use crate::transfer_dag::builder::{TransferDagBuilder, TransferDirection};
        use crate::transfer_dag::capabilities::TransferCapabilities;
        use crate::transfer_dag::graph::TransferNodeKind;
        let hints = test_provider().transfer_optimization_hints();
        let caps = TransferCapabilities::from_provider_hints(ProviderType::PCloud, &hints, false);
        assert_eq!(caps.multipart_threshold, 4 * 1024 * 1024 * 1024);
        let built =
            TransferDagBuilder::shaped_file(TransferDirection::Upload, &caps, 100 * 1024 * 1024);
        assert_eq!(built.profile.upload_parts, 1);
        assert_eq!(built.transfer.len(), 1);
        assert_eq!(
            built.dag.nodes()[built.transfer[0]].kind,
            TransferNodeKind::UploadFile
        );
    }

    // ---- DAG-P1-05C: evidence-backed LockedSingle retention ----

    fn demo_cfg() -> PCloudConfig {
        PCloudConfig::new("client-id", "client-secret", "us")
    }

    /// A pCloud API double holding `tree` (paths; a name without a dot is a
    /// folder). `stat` answers files and `listfolder` folders, as pCloud
    /// does; `renamefile` answers `renamefile_answer` and `renamefolder`
    /// succeeds. Returns a provider on it and every rename call as
    /// `endpoint?query`.
    async fn provider_on_pcloud_tree(
        tree: &'static [&'static str],
        renamefile_answer: &'static str,
    ) -> (
        PCloudProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_on_pcloud_tree_full(tree, renamefile_answer, None, &[]).await
    }

    /// `provider_on_pcloud_tree` with `createfolder_answer` overriding the
    /// `/createfolder` reply (used to script a folder appearing between the
    /// destination check and the create) and `answers` overriding the
    /// catch-all reply of an endpoint (endpoint path, HTTP status, body).
    async fn provider_on_pcloud_tree_full(
        tree: &'static [&'static str],
        renamefile_answer: &'static str,
        createfolder_answer: Option<&'static str>,
        answers: &'static [(&'static str, u16, &'static str)],
    ) -> (
        PCloudProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::get(
            move |uri: axum::http::Uri| {
                let seen = Arc::clone(&seen);
                async move {
                    let url = reqwest::Url::parse(&format!("http://h{uri}")).unwrap();
                    let path = url
                        .query_pairs()
                        .find(|(k, _)| k == "path")
                        .map(|(_, v)| v.to_string())
                        .unwrap_or_default();
                    let name = path.rsplit('/').next().unwrap_or("").to_string();
                    let parent = path.rsplit_once('/').map(|(a, _)| a).unwrap_or_default().to_string();
                    let in_a_known_folder = parent.is_empty() || tree.contains(&parent.as_str());
                    let is_folder = |p: &str| tree.contains(&p) && !p.contains('.');
                    let is_file = |p: &str| tree.contains(&p) && p.contains('.');
                    match uri.path() {
                        "/stat" if path.contains("busy") => (
                            axum::http::StatusCode::OK,
                            r#"{"result":5000,"error":"Internal error."}"#.to_string(),
                        ),
                        "/stat" if is_file(&path) => (
                            axum::http::StatusCode::OK,
                            format!(
                                r#"{{"result":0,"metadata":{{"name":"{name}","isfolder":false,"fileid":7}}}}"#
                            ),
                        ),
                        // As live pCloud answers (2026-09-26): a missing path
                        // in an existing folder is "File or folder not found."
                        // under a code the documentation does not list (the
                        // double takes one outside the documented absence
                        // codes); under a missing folder it is 2002.
                        "/stat" if in_a_known_folder => (
                            axum::http::StatusCode::OK,
                            r#"{"result":2055,"error":"File or folder not found."}"#.to_string(),
                        ),
                        "/stat" => (
                            axum::http::StatusCode::OK,
                            r#"{"result":2002,"error":"A component of parent directory does not exist."}"#
                                .to_string(),
                        ),
                        "/listfolder" if is_folder(&path) => {
                            let id = tree.iter().position(|p| *p == path).unwrap() + 1;
                            (
                                axum::http::StatusCode::OK,
                                format!(
                                    r#"{{"result":0,"metadata":{{"name":"{name}","isfolder":true,"folderid":{id}}}}}"#
                                ),
                            )
                        }
                        "/listfolder" => (
                            axum::http::StatusCode::OK,
                            r#"{"result":2005,"error":"Directory does not exist."}"#.to_string(),
                        ),
                        // Recorded like the catch-all: folder-copy resolves
                        // ids through `resolve_or_create_folder_id`, whose
                        // create step lands here.
                        "/createfolderifnotexists" => {
                            seen.lock().unwrap().push(format!(
                                "{}?{}",
                                uri.path(),
                                urlencoding::decode(uri.query().unwrap_or("")).unwrap()
                            ));
                            let id = tree.len() + 1;
                            (
                                axum::http::StatusCode::OK,
                                format!(
                                    r#"{{"result":0,"metadata":{{"name":"{name}","isfolder":true,"folderid":{id}}}}}"#
                                ),
                            )
                        }
                        // Same recording; `createfolder` refuses an existing
                        // folder, scripted per test through
                        // `createfolder_answer`.
                        "/createfolder" => {
                            seen.lock().unwrap().push(format!(
                                "{}?{}",
                                uri.path(),
                                urlencoding::decode(uri.query().unwrap_or("")).unwrap()
                            ));
                            match createfolder_answer {
                                Some(answer) => (axum::http::StatusCode::OK, answer.to_string()),
                                None => {
                                    let id = tree.len() + 1;
                                    (
                                        axum::http::StatusCode::OK,
                                        format!(
                                            r#"{{"result":0,"metadata":{{"name":"{name}","isfolder":true,"folderid":{id}}}}}"#
                                        ),
                                    )
                                }
                            }
                        }
                        endpoint => {
                            seen.lock().unwrap().push(format!(
                                "{endpoint}?{}",
                                urlencoding::decode(uri.query().unwrap_or("")).unwrap()
                            ));
                            if let Some((_, status, answer)) =
                                answers.iter().find(|(e, _, _)| *e == endpoint)
                            {
                                (
                                    axum::http::StatusCode::from_u16(*status).unwrap(),
                                    answer.to_string(),
                                )
                            } else if endpoint == "/renamefile" {
                                (axum::http::StatusCode::OK, renamefile_answer.to_string())
                            } else if endpoint == "/renamefolder" && is_file(&path) {
                                (
                                    axum::http::StatusCode::OK,
                                    r#"{"result":2005,"error":"Directory does not exist."}"#
                                        .to_string(),
                                )
                            } else {
                                (axum::http::StatusCode::OK, r#"{"result":0}"#.to_string())
                            }
                        }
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

    /// Round 2 of the 4.2.1 review: `rmdir` was `deletefolderrecursive`, so
    /// a folder that still held a file went with it after a listing that
    /// had shown nothing. It is `deletefolder` now, pCloud's own
    /// non-recursive delete (result 2006 on a folder that holds anything),
    /// and only `rmdir_recursive` takes the content along.
    #[tokio::test]
    async fn rmdir_is_pclouds_non_recursive_deletefolder() {
        let (mut provider, calls) = provider_on_pcloud_tree(&["/d"], r#"{"result":0}"#).await;
        provider.rmdir("/d").await.expect("empty folder");
        provider.rmdir_recursive("/d").await.expect("recursive");
        assert_eq!(
            *calls.lock().unwrap(),
            ["/deletefolder?path=/d", "/deletefolderrecursive?path=/d"]
        );
    }

    #[test]
    fn a_folder_pcloud_refuses_as_not_empty_is_directory_not_empty() {
        let refused = classify_pcloud_result(2006, Some("Folder is not empty."));
        assert!(
            matches!(refused, Some(ProviderError::DirectoryNotEmpty(ref m)) if m.contains("2006")),
            "{refused:?}"
        );
    }

    /// `renamefile` with `topath` overwrites a file already there (live on
    /// 2026-09-26: `mv a.txt b.txt` answered 0 and b.txt then held a.txt's
    /// content). A rename onto a file or a folder is refused before any call.
    #[tokio::test]
    async fn rename_refuses_an_occupied_destination_before_renaming() {
        for to in ["/b.txt", "/d"] {
            let (mut provider, calls) =
                provider_on_pcloud_tree(&["/a.txt", "/b.txt", "/d"], r#"{"result":0}"#).await;
            let outcome = provider.rename("/a.txt", to).await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{to}: {outcome:?}"
            );
            {
                let seen_calls = calls.lock().unwrap().clone();
                assert!(seen_calls.is_empty(), "{to}: {:?}", seen_calls);
            }
        }
    }

    /// A folder goes to `renamefolder` directly. The file call went first and
    /// its failure was replaced by the folder call's, so a file whose rename
    /// was refused (here: no access) reported "Directory does not exist".
    #[tokio::test]
    async fn rename_takes_the_call_of_the_source_type_and_keeps_its_error() {
        let (mut provider, calls) = provider_on_pcloud_tree(&["/d"], r#"{"result":0}"#).await;
        provider.rename("/d", "/e").await.expect("folder rename");
        assert_eq!(*calls.lock().unwrap(), ["/renamefolder?path=/d&topath=/e"]);

        let (mut provider, _) =
            provider_on_pcloud_tree(&["/a.txt"], r#"{"result":2003,"error":"Access denied."}"#)
                .await;
        let outcome = provider.rename("/a.txt", "/c.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::PermissionDenied(_))),
            "{outcome:?}"
        );
    }

    /// The text of an absence and of a server error carries pCloud's result
    /// code, which a live run can then record; the text is matched past
    /// surrounding spaces.
    #[test]
    fn an_absence_or_a_server_error_names_its_result_code() {
        let absent = classify_pcloud_result(2055, Some(" File or folder not found.  "));
        assert!(
            matches!(&absent, Some(ProviderError::NotFound(m)) if m.contains("(pCloud result 2055)")),
            "{absent:?}"
        );
        let failed = classify_pcloud_result(5000, Some("Internal error. Try again later."));
        assert!(
            matches!(&failed, Some(ProviderError::ServerError(m)) if m.contains("(pCloud result 5000)")),
            "{failed:?}"
        );
        // Without pCloud's text the message is the code, once.
        let bare = classify_pcloud_result(5000, None);
        assert!(
            matches!(&bare, Some(ProviderError::ServerError(m)) if m.matches("5000").count() == 1),
            "{bare:?}"
        );
    }

    /// Round 4 let only 2005, 2009 and 2010 count as absent, and every rename
    /// to a free name failed live: pCloud answers the stat of a missing path
    /// "File or folder not found." under a code it does not document, and a
    /// path under a missing folder 2002. Both are absent; the rename to a
    /// free name goes out.
    #[tokio::test]
    async fn a_missing_path_as_pcloud_answers_it_is_absent() {
        let (mut provider, calls) = provider_on_pcloud_tree(&["/a.txt"], r#"{"result":0}"#).await;
        provider
            .rename("/a.txt", "/free.txt")
            .await
            .expect("a free name");
        assert_eq!(
            *calls.lock().unwrap(),
            ["/renamefile?path=/a.txt&topath=/free.txt"]
        );
        assert!(matches!(
            provider.stat("/missing/free.txt").await,
            Err(ProviderError::NotFound(_))
        ));
    }

    /// A stat that pCloud refuses with anything but an absence code (here
    /// 5000) said nothing about the path, but it fell to listfolder, whose
    /// 2005 for a file read as NotFound: the look saw a free name and
    /// `renamefile` overwrote. The rename now fails and sends nothing.
    #[tokio::test]
    async fn a_refused_stat_fails_the_rename_closed() {
        let (mut provider, calls) =
            provider_on_pcloud_tree(&["/a.txt", "/busy.txt"], r#"{"result":0}"#).await;
        let outcome = provider.rename("/a.txt", "/busy.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(_))),
            "{outcome:?}"
        );
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A rename onto its own path does nothing and sends nothing.
    #[tokio::test]
    async fn rename_onto_its_own_path_sends_nothing() {
        let (mut provider, calls) = provider_on_pcloud_tree(&["/a.txt"], r#"{"result":0}"#).await;
        provider.rename("/a.txt", "/a.txt").await.expect("no-op");
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// `replace` is the verb for "put this over that" (CLI `edit`, MCP
    /// `remote_edit`, the crypt marker paths): there the overwrite of
    /// `renamefile` is exactly what is asked for, in one call.
    #[tokio::test]
    async fn replace_renames_a_file_over_the_existing_one() {
        let (mut provider, calls) =
            provider_on_pcloud_tree(&["/a.txt", "/b.txt"], r#"{"result":0}"#).await;
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        assert_eq!(
            *calls.lock().unwrap(),
            ["/renamefile?path=/a.txt&topath=/b.txt"]
        );
    }

    /// pCloud's `copyfolder` copies INTO the target folder, addressed by id:
    /// the path form answered 2208 even for a folder just created (live
    /// 2026-11-27). A folder copy resolves the source id, stages the copy in
    /// a hidden folder next to the destination and publishes it with one
    /// `renamefolder`, so `to` exists only once the copy is complete.
    /// `stat` and `listfolder` are not recorded by the double, so the trace
    /// shows the staging create, the copy and the publish; the staging name
    /// is random, so it is matched by prefix and length.
    #[tokio::test]
    async fn server_copy_of_a_folder_creates_the_destination_and_copies_its_content() {
        let (mut provider, calls) =
            provider_on_pcloud_tree(&["/src", "/src/a.txt", "/dest"], r#"{"result":0}"#).await;
        provider
            .server_copy("/src", "/dest/src")
            .await
            .expect("folder copy");
        let seen_calls = calls.lock().unwrap().clone();
        let staging_prefix = "/createfolder?path=/dest/.aeroftp-copy-";
        assert_eq!(seen_calls.len(), 3, "{seen_calls:?}");
        assert!(
            seen_calls[0].starts_with(staging_prefix)
                && seen_calls[0].len() == staging_prefix.len() + 16,
            "{seen_calls:?}"
        );
        assert_eq!(
            seen_calls[1],
            "/copyfolder?folderid=1&tofolderid=4&copycontentonly=1&noover=1"
        );
        assert_eq!(seen_calls[2], "/renamefolder?folderid=4&topath=/dest/src");
    }

    /// A staging name taken before the create stops the copy before any
    /// write: `createfolder` refuses it (2004 maps to AlreadyExists) and
    /// nothing is deleted, because the staging folder was never made.
    #[tokio::test]
    async fn a_taken_staging_name_stops_the_copy_and_nothing_is_deleted() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            Some(r#"{"result":2004,"error":"File or folder already exists."}"#),
            &[],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(seen_calls.len(), 1, "{seen_calls:?}");
        assert!(
            seen_calls[0].starts_with("/createfolder?path=/dest/.aeroftp-copy-"),
            "{seen_calls:?}"
        );
    }

    /// `createfolder` succeeded but named no folderid: the empty staging
    /// folder it made is left in place and reported as such. Removing it by
    /// path could hit a folder another client put at the same path, and the
    /// staging name changes on every retry, so the leftover blocks nothing.
    /// The single recorded call is the create itself: no delete is sent.
    #[tokio::test]
    async fn a_created_folder_without_an_id_is_left_in_place_and_reported() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            Some(r#"{"result":0,"metadata":{"name":"src","isfolder":true}}"#),
            &[],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        match &outcome {
            Err(ProviderError::Other(m)) => {
                assert!(m.contains("may remain"), "{m}");
                assert!(!m.contains("removed"), "{m}");
            }
            other => panic!("expected Other, got {other:?}"),
        }
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(seen_calls.len(), 1, "{seen_calls:?}");
        assert!(
            seen_calls[0].starts_with("/createfolder?path=/dest/.aeroftp-copy-"),
            "{seen_calls:?}"
        );
    }

    /// A failed copy removes only its staging folder, by id: no delete ever
    /// addresses `to`, so a folder another client put there in the meantime
    /// cannot be touched.
    #[tokio::test]
    async fn a_failed_copy_removes_only_its_staging_folder_by_id() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            None,
            &[(
                "/copyfolder",
                200,
                r#"{"result":5000,"error":"Internal error."}"#,
            )],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(_))),
            "{outcome:?}"
        );
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(
            seen_calls.last().map(String::as_str),
            Some("/deletefolderrecursive?folderid=4"),
            "{seen_calls:?}"
        );
        assert!(
            seen_calls
                .iter()
                .all(|c| !c.contains("path=/dest/src") && !c.contains("topath=/dest/src")),
            "{seen_calls:?}"
        );
    }

    /// A copy collision (2004) is AlreadyExists and deletes only the staging
    /// folder by id: `to` is never addressed, so a file another client wrote
    /// there while `noover` protected it is never removed.
    #[tokio::test]
    async fn a_copy_collision_never_deletes_the_destination() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            None,
            &[(
                "/copyfolder",
                200,
                r#"{"result":2004,"error":"File or folder already exists."}"#,
            )],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let seen_calls = calls.lock().unwrap().clone();
        assert!(
            seen_calls.iter().all(|c| !c.contains("/dest/src")),
            "{seen_calls:?}"
        );
        assert_eq!(
            seen_calls.last().map(String::as_str),
            Some("/deletefolderrecursive?folderid=4"),
            "{seen_calls:?}"
        );
    }

    /// A destination that appears between the copy and the publish is left
    /// alone: `renamefolder` refuses the taken name (2004 maps to
    /// AlreadyExists) and the rollback removes only the staging folder by
    /// id, never `to`.
    #[tokio::test]
    async fn a_destination_that_appears_before_the_publish_is_left_alone() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            None,
            &[(
                "/renamefolder",
                200,
                r#"{"result":2004,"error":"File or folder already exists."}"#,
            )],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(seen_calls.len(), 4, "{seen_calls:?}");
        assert!(
            seen_calls[0].starts_with("/createfolder?path=/dest/.aeroftp-copy-"),
            "{seen_calls:?}"
        );
        assert_eq!(
            seen_calls[1],
            "/copyfolder?folderid=1&tofolderid=4&copycontentonly=1&noover=1"
        );
        assert_eq!(seen_calls[2], "/renamefolder?folderid=4&topath=/dest/src");
        assert_eq!(
            seen_calls[3], "/deletefolderrecursive?folderid=4",
            "{seen_calls:?}"
        );
        assert!(
            seen_calls
                .iter()
                .all(|c| !(c.starts_with("/deletefolder") && c.contains("path=/dest/src"))),
            "{seen_calls:?}"
        );
    }

    /// When the staging cleanup fails too, the error keeps the copy's own
    /// text and says the partial copy may remain, with the staging path.
    #[tokio::test]
    async fn a_failed_cleanup_is_reported_with_the_original_error() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            None,
            &[
                (
                    "/copyfolder",
                    200,
                    r#"{"result":5000,"error":"Internal error."}"#,
                ),
                (
                    "/deletefolderrecursive",
                    200,
                    r#"{"result":5000,"error":"Internal error."}"#,
                ),
            ],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        match &outcome {
            Err(ProviderError::ServerError(m)) => {
                assert!(m.contains("Internal error"), "{m}");
                assert!(m.contains("may remain"), "{m}");
                assert!(m.contains(".aeroftp-copy-"), "{m}");
            }
            other => panic!("expected ServerError, got {other:?}"),
        }
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(seen_calls.len(), 3, "{seen_calls:?}");
    }

    /// A publish whose answer is lost (here a 503 after the rename may have
    /// run) is uncertain: the staging folder may already be the published
    /// destination, so nothing is deleted. The error keeps its variant,
    /// says the publish may have completed and names the staging path.
    #[tokio::test]
    async fn an_uncertain_publish_never_deletes_the_copy() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            None,
            &[("/renamefolder", 503, "")],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        match &outcome {
            Err(ProviderError::ServerError(m)) => {
                assert!(m.contains("may have completed"), "{m}");
                assert!(m.contains(".aeroftp-copy-"), "{m}");
            }
            other => panic!("expected ServerError, got {other:?}"),
        }
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(
            seen_calls.last().map(String::as_str),
            Some("/renamefolder?folderid=4&topath=/dest/src"),
            "{seen_calls:?}"
        );
        assert!(
            seen_calls.iter().all(|c| !c.starts_with("/deletefolder")),
            "{seen_calls:?}"
        );
    }

    /// A publish whose reply cannot be read is uncertain for the same
    /// reason: the rename may have committed, so no delete is sent.
    #[tokio::test]
    async fn an_unreadable_publish_reply_never_deletes_the_copy() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            None,
            &[("/renamefolder", 200, "not json")],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::ParseError(_))),
            "{outcome:?}"
        );
        let seen_calls = calls.lock().unwrap().clone();
        assert!(
            seen_calls.iter().all(|c| !c.starts_with("/deletefolder")),
            "{seen_calls:?}"
        );
    }

    /// An uncertain publish that timed out still tells the user where the
    /// copy may be: `Timeout` carries no text, so the error is rewritten
    /// with words before the note is added (the keep_timeout rule: a step
    /// that may be half done describes the state, not a timeout to retry).
    #[test]
    fn an_uncertain_publish_that_timed_out_still_says_where_the_copy_is() {
        let error =
            uncertain_publish_error(ProviderError::Timeout, "/dest/src", "/dest/.aeroftp-copy-x");
        let text = error.to_string();
        assert!(text.contains("timed out"), "{text}");
        assert!(text.contains("may have completed"), "{text}");
        assert!(text.contains("/dest/src"), "{text}");
        assert!(text.contains("/dest/.aeroftp-copy-x"), "{text}");
    }

    /// An uncertain COPY still removes its staging folder: copyfolder does
    /// not move the staging folder, so staging_id still names our own copy
    /// and cleaning it up is right.
    #[tokio::test]
    async fn an_uncertain_copy_still_removes_its_staging_folder() {
        let (mut provider, calls) = provider_on_pcloud_tree_full(
            &["/src", "/src/a.txt", "/dest"],
            r#"{"result":0}"#,
            None,
            &[("/copyfolder", 503, "")],
        )
        .await;
        let outcome = provider.server_copy("/src", "/dest/src").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(_))),
            "{outcome:?}"
        );
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(
            seen_calls.last().map(String::as_str),
            Some("/deletefolderrecursive?folderid=4"),
            "{seen_calls:?}"
        );
    }

    /// A destination name at pCloud's 1023-byte limit still gets a staging
    /// name that fits: the staging basename is a fixed 30 bytes and never
    /// embeds the destination name, which appears only in the publish's
    /// `topath`.
    #[tokio::test]
    async fn a_destination_name_at_the_limit_still_gets_a_short_staging_name() {
        let long_name = "a".repeat(1023);
        let to = format!("/dest/{long_name}");
        let (mut provider, calls) =
            provider_on_pcloud_tree(&["/src", "/dest"], r#"{"result":0}"#).await;
        provider
            .server_copy("/src", &to)
            .await
            .expect("folder copy");
        let seen_calls = calls.lock().unwrap().clone();
        assert_eq!(seen_calls.len(), 3, "{seen_calls:?}");
        let staging_call = seen_calls[0]
            .strip_prefix("/createfolder?path=")
            .expect("a createfolder call");
        let staging_base = staging_call.rsplit('/').next().unwrap();
        assert_eq!(staging_base.len(), 30, "{staging_base}");
        assert!(!staging_base.contains("aaaa"), "{staging_base}");
        assert_eq!(
            seen_calls[1],
            "/copyfolder?folderid=1&tofolderid=3&copycontentonly=1&noover=1"
        );
        assert_eq!(
            seen_calls[2],
            format!("/renamefolder?folderid=3&topath={to}")
        );
    }

    /// `folder_id` only reads: a source that vanished after `stat` answered
    /// is_dir gets NotFound, and no create is ever sent for it (the double
    /// cannot script stat-is_dir and listfolder-NotFound on the same path,
    /// so this exercises `folder_id` directly).
    #[tokio::test]
    async fn the_source_is_never_created_by_the_copy() {
        let (provider, calls) = provider_on_pcloud_tree(&["/src"], r#"{"result":0}"#).await;
        let outcome = provider.folder_id("/ghost").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A file copy is the single `copyfile` call, unchanged.
    #[tokio::test]
    async fn server_copy_of_a_file_is_one_copyfile() {
        let (mut provider, calls) = provider_on_pcloud_tree(&["/a.txt"], r#"{"result":0}"#).await;
        provider
            .server_copy("/a.txt", "/b.txt")
            .await
            .expect("file copy");
        assert_eq!(
            *calls.lock().unwrap(),
            ["/copyfile?path=/a.txt&topath=/b.txt"]
        );
    }

    /// Copying a folder onto a path that already exists would merge the two:
    /// refused before any write.
    #[tokio::test]
    async fn server_copy_of_a_folder_onto_an_existing_path_writes_nothing() {
        let (mut provider, calls) =
            provider_on_pcloud_tree(&["/src", "/dest"], r#"{"result":0}"#).await;
        let outcome = provider.server_copy("/src", "/dest").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A folder cannot be copied into itself or into one of its own
    /// subfolders: refused before any write.
    #[tokio::test]
    async fn server_copy_of_a_folder_into_itself_writes_nothing() {
        let (mut provider, calls) = provider_on_pcloud_tree(&["/src"], r#"{"result":0}"#).await;
        let outcome = provider.server_copy("/src", "/src/inner").await;
        assert!(
            matches!(outcome, Err(ProviderError::InvalidPath(_))),
            "{outcome:?}"
        );
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    mod share_link_tests {
        use super::super::super::share_link_double::{
            count, refused_for, restricted, serve, Calls,
        };
        use super::*;
        use serde_json::{json, Value};

        fn link(linkid: u64, fileid: u64, haspassword: bool, expires: Value) -> Value {
            let mut link = json!({
                "linkid": linkid, "link": format!("https://u.pcloud.link/SecretKey{linkid}"),
                "haspassword": haspassword, "created": "Fri, 01 Jan 2027 22:15:01 +0000",
                // No path: pCloud names the file by its id only.
                "metadata": { "fileid": fileid, "name": "a.txt", "parentfolderid": 0, "isfolder": false },
            });
            if !expires.is_null() {
                link["expires"] = expires;
            }
            link
        }

        fn param(asked: &str, name: &str) -> Option<String> {
            let url = url::Url::parse(&format!("http://pcloud{asked}")).unwrap();
            let found = url.query_pairs().find(|(key, _)| key == name);
            found.map(|(_, value)| value.into_owned())
        }

        /// pCloud with the files `/a.txt` (7) and `/other/a.txt` (99), which
        /// has a link (1),
        /// in the shape of the live answers of 2027-01-01: a file that has a
        /// link answers with that one. `strays` changes the link it makes,
        /// `unstated` is a field only the list states.
        async fn pcloud(
            held: Option<Value>,
            strays: fn(&mut Value),
            unstated: Option<&'static str>,
            delete_fails: bool,
        ) -> (PCloudProvider, Calls) {
            let mut links = vec![link(1, 99, false, Value::Null)];
            links.extend(held);
            // A `late` link is made right after the first look at the list.
            let mut looked = false;
            let (base, calls) = serve(move |_, asked, _| {
                let ok = |mut body: Value| {
                    body["result"] = 0.into();
                    (200, body.to_string())
                };
                match asked.split('?').next().unwrap() {
                    "/stat" if param(asked, "path").unwrap() == "/docs" => (
                        200,
                        json!({ "result": 2009, "error": "File not found." }).to_string(),
                    ),
                    "/listfolder" if param(asked, "path").unwrap() == "/docs" => ok(
                        json!({ "metadata": { "name": "docs", "folderid": 5, "isfolder": true } }),
                    ),
                    "/stat" => {
                        let other = param(asked, "path").unwrap() == "/other/a.txt";
                        let id = if other { 99 } else { 7 };
                        ok(json!({ "metadata": { "name": "a.txt", "fileid": id } }))
                    }
                    "/listpublinks" => {
                        let there = |link: &&Value| looked || link["late"].is_null();
                        let listed: Vec<_> = links.iter().filter(there).collect();
                        let listed = json!({ "publinks": listed });
                        looked = true;
                        ok(listed)
                    }
                    "/getfilepublink" => {
                        // Also a link the list names no file for.
                        let on_file = |link: &&Value| {
                            let id = &link["metadata"]["fileid"];
                            *id == 7 || id.is_null()
                        };
                        if let Some(there) = links.iter().find(on_file) {
                            let mut there = there.clone();
                            if let Some(field) = unstated {
                                there.as_object_mut().unwrap().remove(field);
                            }
                            return ok(there);
                        }
                        let expires = param(asked, "expire").map(|at| {
                            let at = chrono::DateTime::parse_from_str(&at, "%Y-%m-%dT%H:%M:%S%z");
                            at.expect("the documented form").to_rfc2822()
                        });
                        let password = param(asked, "linkpassword").is_some();
                        let mut made = link(2, 7, password, json!(expires));
                        strays(&mut made);
                        if made["unreadable"] == true {
                            return (200, "<html>".into());
                        }
                        links.push(made.clone());
                        if let Some(field) = unstated {
                            made.as_object_mut().unwrap().remove(field);
                        }
                        ok(made)
                    }
                    "/deletepublink" if !delete_fails => {
                        let id = param(asked, "linkid").unwrap();
                        links.retain(|link| link["linkid"] != id.parse::<u64>().unwrap());
                        ok(json!({}))
                    }
                    _ => (
                        200,
                        json!({ "result": 5000, "error": "broken" }).to_string(),
                    ),
                }
            })
            .await;
            let mut provider = fixture_connected();
            provider.api_base_override = Some(base);
            (provider, calls)
        }

        #[tokio::test]
        async fn a_link_carries_what_was_asked_and_says_when_it_ends() {
            // Whatever the answer leaves out is read from the list.
            for unstated in [None, Some("expires"), Some("haspassword")] {
                let (mut pcloud, calls) = pcloud(None, |_| {}, unstated, false).await;
                let end = chrono::Utc::now() + chrono::Duration::days(7);
                let made = pcloud
                    .create_share_link("/a.txt", restricted(None))
                    .await
                    .expect("a link with all that was asked");
                let ends = made.expires_at.expect("the expiry pCloud states");
                let ends = chrono::DateTime::parse_from_rfc3339(&ends).expect(&ends);
                assert!((ends.to_utc() - end).num_seconds().abs() <= 5, "{ends}");
                assert_eq!(count(&calls, "GET /deletepublink"), 0);
            }
        }

        /// It was handed out as the restricted link asked for, unread.
        #[tokio::test]
        async fn a_link_without_what_was_asked_is_removed_and_refused() {
            type Case = (fn(&mut Value), &'static str);
            let cases: [Case; 4] = [
                (|link| link["haspassword"] = false.into(), "the password"),
                (|link| link["expires"] = Value::Null, "the expiry"),
                (
                    |link| link["expires"] = "Thu, 01 Jan 2099 00:00:00 +0000".into(),
                    "the expiry",
                ),
                (|link| link["link"] = Value::Null, "an address"),
            ];
            for (strays, lacking) in cases {
                for delete_fails in [false, true] {
                    let (mut pcloud, calls) = pcloud(None, strays, None, delete_fails).await;
                    let outcome = pcloud.create_share_link("/a.txt", restricted(None)).await;
                    let refused = refused_for(outcome, lacking);
                    assert_eq!(
                        refused.contains("remove it in pCloud"),
                        delete_fails,
                        "{refused}"
                    );
                    assert_eq!(count(&calls, "GET /deletepublink"), 1, "{lacking}");
                }
            }
        }

        /// pCloud keeps one link per file: the one there is somebody's
        /// already.
        #[tokio::test]
        async fn an_existing_link_is_left_alone() {
            let past = json!("Fri, 01 Jan 2021 00:00:00 +0000");
            let cases = [
                (
                    link(3, 7, false, Value::Null),
                    restricted(None),
                    "the password",
                ),
                (
                    link(3, 7, true, Value::Null),
                    restricted(None),
                    "may not be the one",
                ),
                (
                    link(3, 7, false, past),
                    ShareLinkOptions::default(),
                    "has expired",
                ),
            ];
            for (held, asked, why) in cases {
                let (mut pcloud, calls) = pcloud(Some(held), |_| {}, None, false).await;
                refused_for(pcloud.create_share_link("/a.txt", asked).await, why);
                assert_eq!(count(&calls, "GET /deletepublink"), 0, "{why}");
            }
            // The same when only the list states its expiry, and one that
            // still runs comes with the day it ends.
            for (days, works) in [(-2, false), (2, true)] {
                let at = chrono::Utc::now() + chrono::Duration::days(days);
                let held = link(3, 7, false, json!(at.to_rfc2822()));
                let (mut pcloud, calls) = pcloud(Some(held), |_| {}, Some("expires"), false).await;
                let plain = ShareLinkOptions::default();
                let outcome = pcloud.create_share_link("/a.txt", plain).await;
                if works {
                    assert!(outcome.expect("the link there is").expires_at.is_some());
                } else {
                    refused_for(outcome, "has expired");
                }
                assert_eq!(count(&calls, "GET /deletepublink"), 0);
            }
            // One that already ends in time is the answer.
            let soon = chrono::Utc::now() + chrono::Duration::days(2);
            let held = link(3, 7, false, json!(soon.to_rfc2822()));
            let (mut pcloud, calls) = pcloud(Some(held), |_| {}, None, false).await;
            let week = ShareLinkOptions {
                password: None,
                ..restricted(None)
            };
            let same = pcloud.create_share_link("/a.txt", week).await;
            assert!(same.expect("the link there is").url.ends_with("SecretKey3"));
            assert_eq!(count(&calls, "GET /getfilepublink"), 0);
        }

        /// pCloud answers with a link somebody else made since the look at
        /// the list, and nothing tells it from ours: whoever reads the error
        /// learns that theirs may be gone.
        #[tokio::test]
        async fn the_removal_of_a_link_made_at_the_same_moment_is_said() {
            let mut rival = link(3, 7, false, Value::Null);
            rival["late"] = true.into();
            let (mut pcloud, calls) = pcloud(Some(rival), |_| {}, None, false).await;
            let outcome = pcloud.create_share_link("/a.txt", restricted(None)).await;
            refused_for(outcome, "someone else made a link");
            assert_eq!(count(&calls, "GET /deletepublink"), 1);
        }

        /// The password is in the URL of the request, and the link can be
        /// there.
        #[tokio::test]
        async fn an_unreadable_answer_does_not_show_the_password() {
            let (mut pcloud, _) =
                pcloud(None, |link| link["unreadable"] = true.into(), None, false).await;
            let outcome = pcloud.create_share_link("/a.txt", restricted(None)).await;
            refused_for(outcome, "check the file's links there");
        }

        /// The link of a file that the list does not name is found only when
        /// pCloud answers the request with it. Somebody else made it: it was
        /// removed as if this request had.
        #[tokio::test]
        async fn an_existing_link_not_found_before_the_request_is_left_alone() {
            let soon = json!((chrono::Utc::now() + chrono::Duration::days(2)).to_rfc2822());
            let week = || ShareLinkOptions {
                password: None,
                ..restricted(None)
            };
            let unnamed = |haspassword, expires| {
                let mut held = link(3, 7, haspassword, expires);
                held["metadata"] = json!({ "name": "a.txt" });
                held
            };
            for (held, asked, why) in [
                (
                    unnamed(false, Value::Null),
                    restricted(None),
                    "the password",
                ),
                (unnamed(false, Value::Null), week(), "the expiry"),
                (
                    unnamed(true, soon.clone()),
                    restricted(None),
                    "may not be the one",
                ),
            ] {
                let (mut pcloud, calls) = pcloud(Some(held), |_| {}, None, false).await;
                let refused = pcloud.create_share_link("/a.txt", asked).await;
                let refused = refused_for(refused, why);
                assert!(refused.contains("left as it is"), "{refused}");
                assert_eq!(count(&calls, "GET /getfilepublink"), 1, "{why}");
                assert_eq!(count(&calls, "GET /deletepublink"), 0, "{why}");
            }
            let held = unnamed(false, soon);
            let (mut pcloud, _) = pcloud(Some(held), |_| {}, None, false).await;
            let same = pcloud.create_share_link("/a.txt", week()).await;
            assert!(same.expect("the link there is").url.ends_with("SecretKey3"));
        }

        /// pCloud's list gives no path, so no link was ever found by one:
        /// none was listed, and none could be removed.
        #[tokio::test]
        async fn a_files_link_is_listed_and_removed_by_its_id() {
            let held = link(3, 7, true, json!("Thu, 01 Jan 2099 00:00:00 +0000"));
            let (mut pcloud, _) = pcloud(Some(held), |_| {}, None, false).await;
            let listed = pcloud.list_share_links("/a.txt").await.expect("listed");
            assert_eq!(listed.len(), 1, "{}", listed.len());
            assert_eq!(listed[0].id, "3");
            assert!(listed[0].password_protected);
            assert_eq!(
                listed[0].expires_at.as_deref(),
                Some("2099-01-01T00:00:00Z")
            );
            pcloud.remove_share_link("/a.txt").await.expect("removed");
            let left = pcloud.list_share_links("/a.txt").await.expect("listed");
            assert!(left.is_empty());
            pcloud
                .remove_share_link("/a.txt")
                .await
                .expect_err("no link is left to remove");
            // The file of the same name in another folder keeps its link.
            let other = pcloud.list_share_links("/other/a.txt").await;
            let other = other.expect("listed");
            assert_eq!((other.len(), other[0].id.as_str()), (1, "1"));
        }

        /// `stat` answers for files: the link of a folder it does not know,
        /// made in pCloud, could be neither listed nor removed.
        #[tokio::test]
        async fn a_folders_link_is_listed_and_removed_by_its_id() {
            let mut held = link(3, 7, false, Value::Null);
            held["metadata"] = json!({ "folderid": 5, "name": "docs", "isfolder": true });
            let (mut pcloud, _) = pcloud(Some(held), |_| {}, None, false).await;
            let listed = pcloud.list_share_links("/docs").await.expect("listed");
            assert_eq!((listed.len(), listed[0].id.as_str()), (1, "3"));
            pcloud.remove_share_link("/docs").await.expect("removed");
            let left = pcloud.list_share_links("/docs").await.expect("listed");
            assert!(left.is_empty());
            let other = pcloud.list_share_links("/other/a.txt").await;
            assert_eq!(other.expect("listed").len(), 1);
        }
    }

    fn fixture_connected() -> PCloudProvider {
        let mut p = PCloudProvider::connected_for_test(demo_cfg());
        p.test_access_token = Some("fixture-token".to_string());
        p
    }

    /// The access token is a query parameter. A refused connection, and a
    /// request that cannot be built, must not repeat that URL.
    #[tokio::test]
    async fn a_token_query_stays_out_of_a_transport_or_build_error() {
        let provider = fixture_connected();
        let once = HttpRetryConfig {
            max_retries: 0,
            ..HttpRetryConfig::default()
        };
        // Bound and not listening, so Windows refuses at once. A closed
        // port, including port 1, can sit until the client timeout.
        let refused_socket = crate::providers::http_retry::refusal::BoundRefusal::bind();
        let refused_addr = refused_socket.addr();
        let refused = provider
            .get_with_token_policy(&format!("http://{refused_addr}/pcloud"), once.clone())
            .await
            .expect_err("the bound port is not listening");
        drop(refused_socket);
        let text = match &refused {
            ProviderError::NetworkError(message) => message.clone(),
            other => panic!("a refused connection is a network error: {other:?}"),
        };
        assert!(!text.contains("fixture-token"), "{text}");
        assert!(!text.contains("access_token"), "{text}");

        let built = provider
            .get_with_token_policy("http://[", once)
            .await
            .expect_err("the url cannot be built");
        let text = match &built {
            ProviderError::NetworkError(message) => message.clone(),
            other => panic!("an unbuildable request is a network error: {other:?}"),
        };
        assert!(text.contains("Failed to build request"), "{text}");
        assert!(!text.contains("fixture-token"), "{text}");
        assert!(!text.contains("access_token"), "{text}");
    }

    /// Sharing passwords and imported source URLs are query parameters too.
    /// Build failures, connection refusals and timeouts must not expose them.
    #[tokio::test]
    async fn header_authenticated_get_errors_do_not_expose_sensitive_query_urls() {
        let provider = fixture_connected();
        let once = HttpRetryConfig {
            max_retries: 0,
            ..HttpRetryConfig::default()
        };
        let query = "linkpassword=private-share-password&url=https%3A%2F%2Falice%3Aprivate-source-password%40example.invalid%2Fprivate-source";
        let assert_redacted = |error: ProviderError| {
            let text = error.to_string();
            for secret in [
                "linkpassword",
                "private-share-password",
                "private-source-password",
                "example.invalid",
                "private-source",
            ] {
                assert!(!text.contains(secret), "request URL leaked: {text}");
            }
        };

        let refused = crate::providers::http_retry::refusal::BoundRefusal::bind();
        let url = format!("http://{}/getfilepublink?{query}", refused.addr());
        let error = provider
            .get_with_policy(&url, "Bearer fixture", once.clone())
            .await
            .expect_err("bound socket is not listening");
        assert!(
            matches!(&error, ProviderError::NetworkError(_)),
            "{error:?}"
        );
        assert_redacted(error);

        let error = provider
            .get_with_policy(&url, "invalid\nheader", once.clone())
            .await
            .expect_err("invalid header prevents request construction");
        assert!(
            matches!(&error, ProviderError::NetworkError(message) if message.contains("Failed to build request")),
            "{error:?}"
        );
        assert_redacted(error);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/downloadfile",
            axum::routing::get(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                "late"
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = fixture_connected();
        provider.client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .unwrap();
        let error = provider
            .get_with_policy(
                &format!("http://{addr}/downloadfile?{query}"),
                "Bearer fixture",
                once,
            )
            .await
            .expect_err("response headers never arrive before the timeout");
        server.abort();
        assert!(matches!(&error, ProviderError::Timeout), "{error:?}");
        assert_redacted(error);
    }

    /// A provider whose file and thumbnail links name a content host on the
    /// same local fixture, which answers the content with `status`.
    async fn provider_with_content(status: u16) -> PCloudProvider {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let link = format!(r#"{{"result":0,"hosts":["{addr}"],"path":"/content"}}"#);
        let app = axum::Router::new()
            .route(
                "/getfilelink",
                axum::routing::get({
                    let link = link.clone();
                    move || async move { link }
                }),
            )
            .route(
                "/getthumblink",
                axum::routing::get(move || async move { link }),
            )
            .route(
                "/content",
                axum::routing::get(move || async move {
                    let status = axum::http::StatusCode::from_u16(status).unwrap();
                    let body = if status.is_success() {
                        "DATA"
                    } else {
                        "error page"
                    };
                    (status, body)
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        provider
    }

    /// Refused with the status and the start of the error page, which says
    /// what the host objected to.
    fn refused_with_404<T: std::fmt::Debug>(outcome: &Result<T, ProviderError>) -> bool {
        matches!(outcome, Err(ProviderError::TransferFailed(m))
            if m.contains("404") && m.contains("error page"))
    }

    #[tokio::test]
    async fn a_stalled_error_body_still_returns_the_content_hosts_status() {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(|| async {
            let stream = futures_util::stream::once(async {
                Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"temporarily unavailable"))
            })
            .chain(futures_util::stream::pending());
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::body::Body::from_stream(stream),
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            PCloudProvider::content_response(resp),
        )
        .await
        .expect("known HTTP failure must return within the excerpt deadline");
        assert!(
            matches!(&result, Err(ProviderError::TransferFailed(message))
            if message.contains("HTTP 503") && message.contains("temporarily unavailable")),
            "{result:?}"
        );
        server.abort();
    }

    /// The content host serves what pCloud's file link names; a success still
    /// arrives whole through the plain-http fixture.
    #[tokio::test]
    async fn a_download_from_the_content_host_arrives() {
        let mut provider = provider_with_content(200).await;
        assert_eq!(provider.download_to_bytes("/f.txt").await.unwrap(), b"DATA");
    }

    /// A content host answering 404 serves an error page, not the file: the
    /// download fails and writes nothing.
    #[tokio::test]
    async fn a_download_answered_with_an_http_error_fails_and_writes_nothing() {
        let mut provider = provider_with_content(404).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("f.txt");
        let outcome = provider
            .download("/f.txt", out.to_str().unwrap(), None)
            .await;
        assert!(refused_with_404(&outcome), "{outcome:?}");
        assert!(!out.exists());
    }

    /// A success that is not the whole file (204 has no body, 206 only part)
    /// fails like an error, on disk and in memory.
    #[tokio::test]
    async fn a_download_answered_with_less_than_the_whole_file_fails() {
        for status in [204u16, 206] {
            let mut provider = provider_with_content(status).await;
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("f.txt");
            let on_disk = provider
                .download("/f.txt", out.to_str().unwrap(), None)
                .await;
            let in_memory = provider.download_to_bytes("/f.txt").await;
            for outcome in [on_disk.map(|_| ()), in_memory.map(|_| ())] {
                assert!(
                    matches!(outcome, Err(ProviderError::TransferFailed(ref m)) if m.contains(&status.to_string()) && !m.contains("DATA")),
                    "{status}: {outcome:?}"
                );
            }
            assert!(!out.exists(), "{status}");
        }
    }

    #[tokio::test]
    async fn an_in_memory_download_answered_with_an_http_error_fails() {
        let mut provider = provider_with_content(404).await;
        let outcome = provider.download_to_bytes("/f.txt").await;
        assert!(refused_with_404(&outcome), "{outcome:?}");
    }

    /// An error page is not a thumbnail: it would be shown as a broken image.
    #[tokio::test]
    async fn a_thumbnail_answered_with_an_http_error_fails() {
        let mut provider = provider_with_content(404).await;
        let outcome = provider.get_thumbnail("/f.jpg").await;
        assert!(refused_with_404(&outcome), "{outcome:?}");
    }

    #[tokio::test]
    async fn a_trash_refusal_is_an_api_limit_and_a_bad_token_is_still_a_bad_token() {
        // 1000 on a trash endpoint is pCloud saying OAuth cannot use the trash
        // at all, not that the login is broken: the reporter on #397 read the
        // latter, because that is what the message said. 2094 must keep saying
        // what it means, which is why only 1000 is reinterpreted.
        //
        // All four endpoints are exercised, not just the listing. Three of them
        // used to answer through their own `result != 0` branch, so the same
        // code meant different things depending on which one you called, and a
        // test on the listing alone would have passed over that.
        use axum::{routing::get, Json, Router};
        for (result, expect_not_supported) in [(1000u32, true), (2094u32, false)] {
            let body = move || async move {
                Json(serde_json::json!({"result": result, "error": "Log in required."}))
            };
            let app = Router::new()
                .route("/trash_list", get(body))
                .route("/trash_restore", get(body))
                .route("/trash_clear", get(body));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let mut provider = fixture_connected();
            provider.api_base_override = Some(format!("http://{addr}"));

            let outcomes: Vec<(&str, ProviderError)> = vec![
                (
                    "list_trash",
                    provider
                        .list_trash()
                        .await
                        .expect_err("fixture never lists"),
                ),
                (
                    "restore_from_trash",
                    provider
                        .restore_from_trash("1", false)
                        .await
                        .expect_err("fixture never restores"),
                ),
                (
                    "empty_trash",
                    provider
                        .empty_trash()
                        .await
                        .expect_err("fixture never empties"),
                ),
                (
                    "permanent_delete_from_trash",
                    provider
                        .permanent_delete_from_trash("1", false)
                        .await
                        .expect_err("fixture never purges"),
                ),
            ];
            for (endpoint, err) in outcomes {
                match (&err, expect_not_supported) {
                    (ProviderError::NotSupported(m), true) => {
                        assert!(m.contains("pcloud.com"), "{endpoint}: {m}");
                    }
                    (ProviderError::AuthenticationFailed(_), false) => {}
                    _ => panic!("{endpoint} turned result {result} into {err:?}"),
                }
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn single_upload_reports_incremental_progress_and_checks_api_result() {
        use axum::{body::Bytes, routing::post, Router};
        use std::sync::{Arc, Mutex};
        for result in [0, 2009] {
            let app = Router::new().route(
                "/uploadfile",
                post(move |body: Bytes| async move {
                    assert!(body.len() > 128 * 1024);
                    axum::Json(serde_json::json!({"result": result}))
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), vec![7u8; 128 * 1024]).unwrap();
            let updates = Arc::new(Mutex::new(Vec::new()));
            let captured = updates.clone();
            let mut provider = fixture_connected();
            provider.api_base_override = Some(format!("http://{addr}"));
            let outcome = provider
                .upload(
                    file.path().to_str().unwrap(),
                    "/bench.bin",
                    Some(Box::new(move |sent, total| {
                        captured.lock().unwrap().push((sent, total));
                    })),
                )
                .await;
            assert_eq!(outcome.is_ok(), result == 0);
            let updates = updates.lock().unwrap();
            assert!(updates
                .iter()
                .any(|(sent, total)| *sent > 0 && sent < total));
            assert!(updates.windows(2).all(|pair| pair[0].0 <= pair[1].0));
            assert!(updates
                .iter()
                .all(|(sent, total)| *total == 128 * 1024 && sent <= total));
            // 100 percent is the acknowledgement, not the last chunk: a failed
            // upload must never have reported a completed one.
            if result == 0 {
                assert_eq!(updates.last(), Some(&(128 * 1024, 128 * 1024)));
            } else {
                assert!(updates.iter().all(|(sent, total)| sent < total));
            }
            server.abort();
        }
    }

    #[test]
    fn retained_locked_single_executor_and_composition() {
        use crate::provider_transfer_executor::{
            compose_runtime_transfer_capabilities, resolve_session_model,
        };
        use crate::providers::ProviderTransferExecutorKind;
        use crate::transfer_dag::Capability;

        let p = fixture_connected();
        assert_eq!(
            p.transfer_executor_kind(),
            ProviderTransferExecutorKind::LockedSingle
        );
        // Default trait clone is fail-closed NotSupported → not a transfer worker.
        assert!(p.clone_for_transfer().is_err());

        let can_clone = p.clone_for_transfer().is_ok();
        let caps = compose_runtime_transfer_capabilities(
            &p.transfer_capabilities(),
            p.transfer_executor_kind(),
            can_clone,
        );
        // LockedSingle keeps file/session serial, and one chunk slot chains parts.
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.session_pool, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
        assert_eq!(caps.max_chunk_slots, Some(1));
        assert_eq!(caps.rate_limited_api, Capability::Supported);

        let model = resolve_session_model(
            ProviderType::PCloud,
            &caps,
            p.transfer_executor_kind(),
            can_clone,
            p.transfer_executor_max_sessions(),
            8,
        );
        assert!(matches!(
            model,
            crate::provider_transfer_executor::ProviderExecutorSessionModel::LockedSingle { .. }
        ));
        assert_eq!(model.max_leases(), 1);
    }

    #[test]
    fn live_blocker_code_2068_is_documented_constant() {
        // Regression anchor for the live evidence that closed promotion:
        // concurrent upload_write → result 2068 "Error writing to upload".
        assert_eq!(PCLOUD_RESULT_WRITE_ERROR, 2068);
    }

    #[tokio::test]
    async fn upload_write_result_4006_is_rate_limited() {
        use axum::{http::StatusCode, routing::put, Router};

        let app = Router::new().route(
            "/upload_write",
            put(|| async {
                (
                    StatusCode::OK,
                    axum::Json(serde_json::json!({
                        "result": 4006,
                        "error": "Throttle limit reached"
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

        let mut primary = fixture_connected();
        primary.api_base_override = Some(format!("http://{addr}"));
        let meta = PCloudMultipartMeta {
            uploadid: 1,
            folderid: 0,
            name: "t.bin".into(),
            total: 64,
            part: 64,
            mtime: None,
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/t.bin".into(),
        };
        let err = primary
            .upload_part(&handle, 1, vec![9u8; 8])
            .await
            .expect_err("throttle");
        let te = crate::transfer_dag::TransferError::from_provider(&err);
        assert_eq!(te.kind, crate::transfer_dag::TransferErrorKind::RateLimited);
        assert!(te.is_congestion());
        server.abort();
    }

    #[tokio::test]
    async fn an_upload_can_recover_after_a_connection_refused_before_sending() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = reserved.local_addr().unwrap();
        drop(reserved); // First build deliberately has no listening server.
        let builds = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = Arc::new(Mutex::new(None));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = PCloudProvider::send_upload_after_connect_failure(
            || {
                let attempt = builds.fetch_add(1, Ordering::SeqCst);
                if attempt == 1 {
                    let listener = std::net::TcpListener::bind(addr).unwrap();
                    listener.set_nonblocking(true).unwrap();
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    let received = seen.clone();
                    let app = axum::Router::new().route(
                        "/upload",
                        axum::routing::post(move |body: bytes::Bytes| {
                            received.lock().unwrap().push(body.to_vec());
                            async { r#"{"result":0}"# }
                        }),
                    );
                    *server.lock().unwrap() = Some(tokio::spawn(async move {
                        axum::serve(listener, app).await.unwrap()
                    }));
                }
                let request = client
                    .post(format!("http://{addr}/upload"))
                    .body("complete payload");
                async move { Ok(request) }
            },
            &HttpRetryConfig {
                max_retries: 2,
                base_delay_ms: 1,
                max_delay_ms: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(builds.load(Ordering::SeqCst), 2);
        assert_eq!(*seen.lock().unwrap(), vec![b"complete payload".to_vec()]);
        server.lock().unwrap().take().unwrap().abort();
    }

    #[tokio::test]
    async fn connection_only_upload_recovery_does_not_replay_responses_or_timeouts() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for (status, delay) in [(503, false), (200, false), (200, true)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = axum::Router::new().route(
                "/upload",
                axum::routing::post(move |_: bytes::Bytes| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if delay {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            "malformed acknowledgement",
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut builds = 0;
            let response = PCloudProvider::send_upload_after_connect_failure(
                || {
                    builds += 1;
                    let request = client
                        .post(format!("http://{addr}/upload"))
                        .timeout(std::time::Duration::from_millis(50))
                        .body("payload");
                    async move { Ok(request) }
                },
                &HttpRetryConfig {
                    max_retries: 2,
                    base_delay_ms: 1,
                    max_delay_ms: 1,
                    ..Default::default()
                },
            )
            .await;
            if delay {
                assert!(matches!(response, Err(ProviderError::Timeout)));
            } else {
                let response = response.unwrap();
                assert_eq!(response.status().as_u16(), status);
                if status == 200 {
                    assert!(response.json::<serde_json::Value>().await.is_err());
                }
            }
            assert_eq!(builds, 1);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            server.abort();
        }
    }

    #[tokio::test]
    async fn connection_only_upload_recovery_exhausts_its_budget() {
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = reserved.local_addr().unwrap();
        drop(reserved);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut builds = 0;
        let response = PCloudProvider::send_upload_after_connect_failure(
            || {
                builds += 1;
                let request = client.post(format!("http://{addr}/upload")).body("payload");
                async move { Ok(request) }
            },
            &HttpRetryConfig {
                max_retries: 2,
                base_delay_ms: 1,
                max_delay_ms: 1,
                ..Default::default()
            },
        )
        .await;
        assert!(response.is_err());
        assert_eq!(builds, 3);
    }

    /// HTTP 429 is a refusal, not an uncertain write. The executor no longer
    /// repeats these uploads, so this loop keeps the bounded retry. A 5xx
    /// stays on the single-attempt path covered above.
    #[tokio::test]
    async fn a_429_refusal_is_retried_and_then_the_budget_stops() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        async fn serve(
            always_refuse: bool,
        ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = axum::Router::new().route(
                "/upload",
                axum::routing::post(move || {
                    let n = seen.fetch_add(1, Ordering::SeqCst);
                    async move {
                        let status = if always_refuse || n == 0 {
                            axum::http::StatusCode::TOO_MANY_REQUESTS
                        } else {
                            axum::http::StatusCode::OK
                        };
                        (status, [("retry-after", "0")], "refused")
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("http://{addr}/upload"), calls, server)
        }

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let fast = HttpRetryConfig {
            max_retries: 2,
            base_delay_ms: 1,
            max_delay_ms: 1,
            ..Default::default()
        };

        let (url, calls, server) = serve(false).await;
        let mut builds = 0;
        let response = PCloudProvider::send_upload_after_connect_failure(
            || {
                builds += 1;
                let request = client.post(&url).body("payload");
                async move { Ok(request) }
            },
            &fast,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(builds, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.abort();

        let (url, calls, server) = serve(true).await;
        let mut builds = 0;
        let response = PCloudProvider::send_upload_after_connect_failure(
            || {
                builds += 1;
                let request = client.post(&url).body("payload");
                async move { Ok(request) }
            },
            &HttpRetryConfig {
                max_retries: 1,
                ..fast.clone()
            },
        )
        .await
        .unwrap();
        assert_eq!(response.status(), 429);
        assert_eq!(builds, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    /// A 429 retry sends the original file again from the start. The refused
    /// body must not keep the kernel offset that the next attempt rewinds.
    #[tokio::test]
    async fn upload_sends_the_original_file_again_after_a_429() {
        use std::sync::{Arc, Mutex};

        use crate::providers::upload_progress::fixture::{assert_real_progress, recorder};

        let size = 300 * 1024;
        let payload = (0..size as u32)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &payload).unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let seen = bodies.clone();
        let app = axum::Router::new().route(
            "/uploadfile",
            axum::routing::post(move |body: bytes::Bytes| {
                seen.lock().unwrap().push(body.to_vec());
                let n = seen.lock().unwrap().len();
                async move {
                    let status = if n == 1 {
                        axum::http::StatusCode::TOO_MANY_REQUESTS
                    } else {
                        axum::http::StatusCode::OK
                    };
                    (status, [("retry-after", "0")], r#"{"result":0}"#)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.bin", Some(callback))
            .await;
        server.abort();
        assert!(outcome.is_ok(), "{outcome:?}");
        let bodies = bodies.lock().unwrap();
        assert_eq!(
            bodies.len(),
            2,
            "a 429 is one retry, then the stored upload"
        );
        for body in bodies.iter() {
            let found = body.windows(16).position(|window| window == &payload[..16]);
            let start = found.unwrap_or(usize::MAX);
            assert_eq!(
                body.get(start..start + payload.len()),
                Some(payload.as_slice()),
                "a retry sent a short or mixed body, len {}",
                body.len()
            );
        }
        assert_real_progress(&updates.lock().unwrap(), size as u64, true);
    }

    #[tokio::test]
    async fn an_upload_save_committed_before_503_is_not_replayed() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let saves = Arc::new(AtomicUsize::new(0));
        let seen = saves.clone();
        let app = axum::Router::new().route(
            "/upload_save",
            axum::routing::get(move |uri: axum::http::Uri| {
                let ordinal = seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    let url = reqwest::Url::parse(&format!("http://fixture{uri}")).unwrap();
                    let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
                    assert_eq!(query.get("uploadid").unwrap(), "42");
                    assert_eq!(query.get("folderid").unwrap(), "2");
                    assert_eq!(query.get("name").unwrap(), "t.bin");
                    // Model a save that commits, but its acknowledgement is lost
                    // behind a gateway 503. Replaying would add another revision.
                    if ordinal == 0 {
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            r#"{"result":5000}"#,
                        )
                    } else {
                        (axum::http::StatusCode::OK, r#"{"result":0}"#)
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = fixture_connected();
        p.api_base_override = Some(format!("http://{addr}"));
        let meta = PCloudMultipartMeta {
            uploadid: 42,
            folderid: 2,
            name: "t.bin".into(),
            total: 4,
            part: 4,
            mtime: None,
        };
        let outcome = p
            .complete_multipart_upload(
                MultipartHandle {
                    upload_id: meta.encode(),
                    remote_path: "/t.bin".into(),
                },
                vec![UploadedPart {
                    part_number: 1,
                    etag: String::new(),
                }],
            )
            .await;
        assert!(
            matches!(&outcome, Err(ProviderError::ServerError(message)) if message.contains("may have completed")),
            "{outcome:?}"
        );
        assert_eq!(saves.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn upload_create_and_save_result_4006_are_rate_limited() {
        use axum::{http::StatusCode, routing::get, Router};

        let throttled = || async {
            (
                StatusCode::OK,
                axum::Json(serde_json::json!({
                    "result": 4006,
                    "error": "Throttle limit reached"
                })),
            )
        };
        let app = Router::new()
            .route("/upload_create", get(throttled))
            .route("/upload_save", get(throttled));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut primary = fixture_connected();
        primary.api_base_override = Some(format!("http://{addr}"));

        let create_err = primary.upload_create().await.expect_err("create throttle");
        let create_te = crate::transfer_dag::TransferError::from_provider(&create_err);
        assert_eq!(
            create_te.kind,
            crate::transfer_dag::TransferErrorKind::RateLimited
        );
        assert!(create_te.is_congestion());

        let meta = PCloudMultipartMeta {
            uploadid: 1,
            folderid: 2,
            name: "t.bin".into(),
            total: 64,
            part: 64,
            mtime: None,
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/t.bin".into(),
        };
        let save_err = primary
            .complete_multipart_upload(
                handle,
                vec![UploadedPart {
                    part_number: 1,
                    etag: String::new(),
                }],
            )
            .await
            .expect_err("save throttle");
        let save_te = crate::transfer_dag::TransferError::from_provider(&save_err);
        assert_eq!(
            save_te.kind,
            crate::transfer_dag::TransferErrorKind::RateLimited
        );
        assert!(save_te.is_congestion());
        server.abort();
    }

    #[tokio::test]
    async fn upload_write_sends_offset_contract_and_no_secret_in_url() {
        use std::sync::{Arc, Mutex};

        use axum::{extract::Request, http::StatusCode, routing::put, Router};

        let urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let urls_h = Arc::clone(&urls);
        let app = Router::new().route(
            "/upload_write",
            put(move |req: Request| {
                let urls = Arc::clone(&urls_h);
                async move {
                    urls.lock().unwrap().push(req.uri().to_string());
                    let _ = axum::body::to_bytes(req.into_body(), 64 * 1024).await;
                    (StatusCode::OK, axum::Json(serde_json::json!({"result": 0})))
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
        primary.api_base_override = Some(format!("http://{addr}"));
        let meta = PCloudMultipartMeta {
            uploadid: 42,
            folderid: 0,
            name: "t.bin".into(),
            total: 64,
            part: 64,
            mtime: None,
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/t.bin".into(),
        };
        assert!(!handle.upload_id.contains("fixture-token"));
        primary
            .upload_part(&handle, 1, vec![7u8; 12])
            .await
            .expect("write");
        let url = urls.lock().unwrap()[0].clone();
        assert!(url.contains("uploadid=42"));
        assert!(url.contains("uploadoffset=0"));
        assert!(
            !url.contains("uploadsize="),
            "unverified uploadsize must not be sent blindly"
        );
        assert!(!url.contains("fixture-token"));
        assert!(!url.contains("access_token"));
        server.abort();
    }

    #[test]
    fn clone_multipart_worker_helper_returns_none_under_locked_single() {
        use crate::transfer_multipart::clone_multipart_worker;

        let disconnected = PCloudProvider::new(demo_cfg());
        assert!(clone_multipart_worker(&disconnected).is_none());

        let connected = fixture_connected();
        // LockedSingle: no clone_for_transfer override → helper stays None.
        assert!(clone_multipart_worker(&connected).is_none());
    }

    /// Revoking one link out of the Manage list deletes that link, by the
    /// `linkid` the list gave it. Through the path alone the backend took
    /// the first public link on the item, a different one when it has two.
    #[tokio::test]
    async fn revoking_a_listed_link_deletes_that_linkid() {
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
                async { (axum::http::StatusCode::OK, r#"{"result":0}"#) }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));

        provider
            .remove_share_link_by_id("/a.txt", "42")
            .await
            .expect("deleted");
        let refused = provider.remove_share_link_by_id("/a.txt", "42&x=1").await;
        assert!(
            matches!(refused, Err(ProviderError::InvalidPath(_))),
            "{refused:?}"
        );
        assert_eq!(*calls.lock().unwrap(), ["GET /deletepublink?linkid=42"]);
    }

    /// The versions gate stays shut: pCloud refuses `listrevisions` to an
    /// OAuth token (see `supports_versions`), so neither the dialog, the CLI
    /// nor the agent tools offer versions they cannot list. Every version
    /// call answers NotSupported before any request: a gate or an override
    /// brought back without a backend that answers turns this red.
    #[tokio::test]
    async fn pcloud_offers_no_versions_to_an_oauth_session() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback({
            let requests = requests.clone();
            move || async move {
                requests.fetch_add(1, Ordering::SeqCst);
                r#"{"result":0,"revisions":[]}"#
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.api_base_override = Some(format!("http://{addr}"));
        assert!(!provider.supports_versions());

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("v.txt");
        let listed = provider.list_versions("/f.txt").await;
        let downloaded = provider
            .download_version("/f.txt", "7", out.to_str().unwrap())
            .await;
        let restored = provider.restore_version("/f.txt", "7").await;
        server.abort();
        assert!(
            matches!(listed, Err(ProviderError::NotSupported(_))),
            "{listed:?}"
        );
        assert!(
            matches!(downloaded, Err(ProviderError::NotSupported(_))),
            "{downloaded:?}"
        );
        assert!(
            matches!(restored, Err(ProviderError::NotSupported(_))),
            "{restored:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert!(!out.exists());
    }

    #[test]
    fn error_with_note_keeps_quota_exceeded_variant_and_appends_note() {
        let note = "cleanup could not remove staging folder";
        let annotated =
            super::error_with_note(ProviderError::QuotaExceeded("account full".into()), note);
        assert!(
            matches!(&annotated, ProviderError::QuotaExceeded(m) if m.contains(note)),
            "QuotaExceeded must keep its variant and carry the note: {annotated:?}"
        );
    }

    #[test]
    fn error_with_note_logs_note_and_preserves_timeout_variant() {
        struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || CaptureWriter(sink.clone()))
            .finish();
        let note = "cleanup could not remove staging folder";
        let annotated = crate::log_capture::with_default(subscriber, || {
            super::error_with_note(ProviderError::Timeout, note)
        });
        assert!(
            matches!(annotated, ProviderError::Timeout),
            "Timeout variant must be preserved: {annotated:?}"
        );
        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains(note),
            "non-message variant note must be logged: {logged:?}"
        );
        assert!(
            logged.contains("Timeout"),
            "logged warning must name the error: {logged:?}"
        );
    }

    #[tokio::test]
    async fn a_cleanup_warning_excludes_provider_reflected_credentials() {
        struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (provider, _calls) = provider_on_pcloud_tree_full(
            &["/src"],
            r#"{"result":0}"#,
            None,
            &[(
                "/deletefolderrecursive",
                200,
                r#"{"result":5000,"error":"delete failed for https://eapi.pcloud.com/deletefolderrecursive?access_token=SYNTHETIC-PCLOUD-TOKEN-42"}"#,
            )],
        )
        .await;
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || CaptureWriter(sink.clone()))
            .finish();
        let _guard = crate::log_capture::set_default(subscriber);
        let outcome = provider
            .remove_staging_or_note(4, "/staging/.aeroftp-test", ProviderError::Timeout)
            .await;
        assert!(matches!(outcome, ProviderError::Timeout), "{outcome:?}");
        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("removing the partial copy at '/staging/.aeroftp-test' failed too"),
            "cleanup warning must retain the staging path: {logged:?}"
        );
        assert!(
            !logged.contains("SYNTHETIC-PCLOUD-TOKEN-42"),
            "provider-reflected token reached the warning: {logged:?}"
        );
        assert!(
            !logged.contains("delete failed"),
            "provider-supplied cleanup text must stay out of the warning: {logged:?}"
        );
    }

    /// A pCloud double holding the folders `/src` and `/dest` and the file
    /// `/a.txt`, whose first folder rename is refused with 429.
    async fn stop_double() -> (
        PCloudProvider,
        std::sync::Arc<crate::providers::copy_stop::fixture::Seen>,
    ) {
        use crate::providers::copy_stop::fixture;
        let (base, seen) = fixture::serve(|request, nth| {
            let request = urlencoding::decode(request).unwrap().to_string();
            let is = |endpoint: &str| request.contains(&format!("/{endpoint}?"));
            let at = |path: &str| {
                request.contains(&format!("path={path} "))
                    || request.contains(&format!("path={path}&"))
            };
            let folder = |id: u32| {
                format!(
                    r#"{{"result":0,"metadata":{{"name":"x","isfolder":true,"folderid":{id}}}}}"#
                )
            };
            if is("stat") && at("/a.txt") {
                return fixture::reply(
                    200,
                    r#"{"result":0,"metadata":{"name":"a.txt","isfolder":false,"fileid":7}}"#,
                );
            }
            if is("listfolder") && at("/src") {
                return fixture::reply(200, folder(1));
            }
            if is("listfolder") && at("/dest") {
                return fixture::reply(200, folder(2));
            }
            if is("stat") || is("listfolder") {
                return fixture::reply(
                    200,
                    r#"{"result":2055,"error":"File or folder not found."}"#,
                );
            }
            if is("createfolder") {
                return fixture::reply(200, folder(3));
            }
            if is("renamefolder") && nth == 1 {
                return fixture::reply(429, "");
            }
            fixture::reply(200, r#"{"result":0}"#)
        })
        .await;
        let mut provider = fixture_connected();
        provider.api_base_override = Some(base);
        (provider, seen)
    }

    /// A Stop during the lookups of a file or a folder copy writes nothing.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::stoppable;
        let (mut provider, seen) = stop_double().await;
        for (from, to) in [("/a.txt", "/b.txt"), ("/src", "/dest/src")] {
            seen.stop_on(Some("/stat"));
            let outcome = stoppable(seen.as_ref(), provider.server_side_copy(from, to)).await;
            assert!(
                matches!(outcome, Err(ProviderError::Cancelled)),
                "{outcome:?}"
            );
            for write in ["/copyfile", "/createfolder", "/copyfolder"] {
                assert_eq!(seen.count(write), 0, "{from}: {write}");
            }
        }
    }

    /// A Stop between the staging folder and the copy into it removes the
    /// staging folder; one during that copy still gives it its name.
    #[tokio::test]
    async fn a_stop_leaves_no_staging_folder() {
        use crate::providers::copy_stop::stoppable;
        let (mut provider, seen) = stop_double().await;
        seen.stop_on(Some("/createfolder"));
        let outcome = stoppable(
            seen.as_ref(),
            provider.server_side_copy("/src", "/dest/src"),
        )
        .await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.count("/copyfolder"), 0);
        assert_eq!(seen.count("/deletefolderrecursive?folderid=3"), 1);

        seen.stop_on(Some("/copyfolder"));
        stoppable(
            seen.as_ref(),
            provider.server_side_copy("/src", "/dest/src"),
        )
        .await
        .expect("a whole copy");
        assert_eq!(seen.count("/renamefolder"), 2);
        assert_eq!(seen.count("/deletefolderrecursive"), 0);
    }

    /// A copy pCloud refuses still loses its staging folder after a Stop,
    /// also when the removal is refused at first, and keeps its own error.
    #[tokio::test]
    async fn a_stop_during_a_failed_copy_still_removes_the_staging_folder() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|request, nth| {
            let folder = |id: u32| {
                format!(
                    r#"{{"result":0,"metadata":{{"name":"x","isfolder":true,"folderid":{id}}}}}"#
                )
            };
            let request = urlencoding::decode(request).unwrap().to_string();
            if request.contains("/listfolder?") && !request.contains("/dest/src") {
                return fixture::reply(200, folder(1));
            }
            if request.contains("/createfolder?") {
                return fixture::reply(200, folder(3));
            }
            if request.contains("/copyfolder?") {
                return fixture::reply(200, r#"{"result":2008,"error":"User is over quota."}"#);
            }
            if request.contains("/deletefolderrecursive?") {
                return fixture::reply(if nth == 1 { 429 } else { 200 }, r#"{"result":0}"#);
            }
            fixture::reply(
                200,
                r#"{"result":2055,"error":"File or folder not found."}"#,
            )
        })
        .await;
        let mut provider = fixture_connected();
        provider.api_base_override = Some(base);
        seen.stop_on(Some("/copyfolder?"));
        let copy = provider.server_side_copy("/src", "/dest/src");
        let error = stoppable(seen.as_ref(), copy).await.unwrap_err();
        assert!(error.to_string().contains("over quota"), "{error:?}");
        assert_eq!(seen.count("/deletefolderrecursive?folderid=3"), 2);
    }

    /// A Stop while a refused copy waits to be sent again removes the staging
    /// folder, also when the removal is refused at first, and says so when
    /// the folder may remain.
    #[tokio::test]
    async fn a_stop_during_a_refused_copy_removes_the_staging_folder_or_says_it_remains() {
        use crate::providers::copy_stop::{fixture, stoppable};
        for removable in [true, false] {
            let (base, seen) = fixture::serve(move |request, nth| {
                let folder = |id: u32| {
                    format!(
                        r#"{{"result":0,"metadata":{{"name":"x","isfolder":true,"folderid":{id}}}}}"#
                    )
                };
                let request = urlencoding::decode(request).unwrap().to_string();
                if request.contains("/listfolder?") && !request.contains("/dest/src") {
                    return fixture::reply(200, folder(1));
                }
                if request.contains("/createfolder?") {
                    return fixture::reply(200, folder(3));
                }
                if request.contains("/copyfolder?") {
                    return fixture::reply(429, "");
                }
                if request.contains("/deletefolderrecursive?") && removable {
                    return fixture::reply(if nth == 1 { 429 } else { 200 }, r#"{"result":0}"#);
                }
                fixture::reply(
                    200,
                    r#"{"result":2055,"error":"File or folder not found."}"#,
                )
            })
            .await;
            let mut provider = fixture_connected();
            provider.api_base_override = Some(base);
            seen.stop_on(Some("/copyfolder?"));
            let copy = provider.server_side_copy("/src", "/dest/src");
            let error = stoppable(seen.as_ref(), copy).await.unwrap_err();
            let as_expected = match &error {
                ProviderError::Cancelled => removable,
                ProviderError::PartialCopy(message) => !removable && message.contains("may remain"),
                _ => false,
            };
            assert!(as_expected, "removable {removable}: {error:?}");
            assert_eq!(seen.count("/copyfolder?"), 1);
            let removals = seen.count("/deletefolderrecursive?folderid=3");
            assert_eq!(removals, if removable { 2 } else { 1 });
        }
    }
}
