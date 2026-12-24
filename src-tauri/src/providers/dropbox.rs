//! Dropbox Storage Provider
//!
//! Implements StorageProvider for Dropbox using the Dropbox API v2.
//! Uses OAuth2 for authentication.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::Deserialize;
use std::collections::HashMap;
use tracing::info;

use super::{
    oauth2::{OAuth2Manager, OAuthConfig, OAuthProvider},
    sanitize_api_error, LockInfo, MultipartHandle, ProviderConfig, ProviderError,
    ProviderTransferExecutorKind, ProviderType, RemoteEntry, ShareLinkCapabilities, ShareLinkInfo,
    ShareLinkOptions, ShareLinkResult, StorageInfo, StorageProvider, UploadedPart,
};

/// Dropbox API endpoints
const API_BASE: &str = "https://api.dropboxapi.com/2";

/// The Dropbox root holds no shared link of its own: an empty path asks
/// Dropbox for every link of the account.
fn refuse_root_share(full_path: &str) -> Result<(), ProviderError> {
    if full_path.is_empty() || full_path == "/" {
        return Err(ProviderError::InvalidPath(
            "the Dropbox root has no shared link; pick a file or a folder".to_string(),
        ));
    }
    Ok(())
}

fn dropbox_other_access(level: &str) -> ProviderError {
    ProviderError::Other(format!(
        "The file already has a shared link with {} access, and Dropbox cannot change the access of an existing link; revoke it and create the link again",
        if level == "editor" { "edit" } else { "view" }
    ))
}

fn dropbox_unstated_access() -> ProviderError {
    ProviderError::Other(
        "Dropbox does not say whether the file's existing shared link gives view or edit access, so it is not handed out as the one asked for; it was left as it is, and Dropbox shows its access".to_string(),
    )
}

/// A Dropbox reply as an error shows it: without the password sent, in
/// any JSON spelling, and withheld when that password is too short to cut
/// out.
fn dropbox_reply_shown(text: &str, sent: &[String]) -> String {
    match super::json_reply_without_sent_values(text, sent) {
        Some(shown) => sanitize_api_error(&shown),
        None => super::reply_with_a_sent_value(text.len()),
    }
}

/// The `.tag` of a Dropbox error reply, when it is one of Dropbox's
/// identifiers (`path`, `access_denied`), and no other part of the reply.
fn dropbox_error_tag(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|reply| {
            reply
                .pointer("/error/.tag")
                .and_then(serde_json::Value::as_str)
                .filter(|tag| {
                    !tag.is_empty()
                        && tag.len() <= 64
                        && tag.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                })
                .map(str::to_string)
        })
        .unwrap_or_else(|| "no error tag".to_string())
}

/// A shared link as Dropbox describes one (`SharedLinkMetadata`).
#[derive(Debug, Deserialize)]
struct DropboxSharedLink {
    url: String,
    #[serde(default)]
    expires: Option<String>,
    #[serde(default)]
    link_permissions: Option<serde_json::Value>,
}

impl DropboxSharedLink {
    fn permission_tag(&self, field: &str) -> Option<&str> {
        self.link_permissions
            .as_ref()?
            .get(field)?
            .get(".tag")?
            .as_str()
    }

    /// `viewer` or `editor`, when Dropbox says.
    fn access_level(&self) -> Option<&str> {
        self.permission_tag("link_access_level")
    }

    /// Whether the link asks for a password: `require_password`, or the
    /// older visibility (`password`, `team_and_password`); `None` when the
    /// answer says neither.
    fn password_protected(&self) -> Option<bool> {
        if let Some(required) = self
            .link_permissions
            .as_ref()
            .and_then(|lp| lp.get("require_password"))
            .and_then(serde_json::Value::as_bool)
        {
            return Some(required);
        }
        self.permission_tag("resolved_visibility")
            .map(|tag| matches!(tag, "password" | "team_and_password"))
    }
}
const CONTENT_BASE: &str = "https://content.dropboxapi.com/2";

/// Threshold above which legacy `upload()` switches to the upload session
/// path. The trait runner's multipart graph is gated on the same boundary
/// via `multipart_threshold` so single small files keep the legacy single-PUT
/// path and only large files fan out into `UploadPart` nodes.
const DROPBOX_SESSION_THRESHOLD: u64 = 150 * 1024 * 1024;

/// Trait-side chunk size. Aligns with the legacy 128 MiB but smaller so the
/// runner emits a larger number of `UploadPart` nodes the AIMD controller can
/// actually schedule in parallel. 8 MiB stays well under Dropbox's 150 MiB
/// per-chunk cap.
const DROPBOX_MULTIPART_PART_SIZE: u64 = 8 * 1024 * 1024;

/// Honest file/session ceiling for concurrent upload-session part workers
/// (DAG-P1-05B). Matches `multipart_max_parallel` and the AIMD default.
const DROPBOX_TRANSFER_MAX_SESSIONS: u16 = 4;

/// Opaque metadata threaded through `MultipartHandle.upload_id` for the
/// Dropbox concurrent-session multipart trait. Carries the session id plus
/// `total_size` / `part_size` (so `upload_part` rebuilds the byte offset
/// from `part_number` alone) and the normalised destination path needed by
/// the `upload_session/finish` commit body.
/// What a failed upload session says: Dropbox's summary of the error, or the
/// body without any session id, which must not reach a message or a log.
fn session_error_text(body: &str) -> String {
    let summary = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|json| json.get("error_summary")?.as_str().map(str::to_string));
    let text = summary.unwrap_or_else(|| {
        static SESSION_ID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r#""[a-z_]*session_id"\s*:\s*"[^"]*""#).expect("a valid pattern")
        });
        SESSION_ID
            .replace_all(body, r#""session_id":"***""#)
            .into_owned()
    });
    sanitize_api_error(&text)
}

/// The `CommitInfo` of an upload, with the file's date when it is known:
/// otherwise Dropbox dates it when it stored it.
fn commit_arg(path: &str, client_modified: Option<&str>) -> serde_json::Value {
    let mut commit = serde_json::json!({
        "path": path,
        "mode": "overwrite",
        "autorename": false,
        "mute": false
    });
    if let Some(date) = client_modified {
        commit["client_modified"] = serde_json::json!(date);
    }
    commit
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
struct DropboxMultipartMeta {
    session_id: String,
    total: u64,
    part: u64,
    path: String,
    /// The local file's date, kept at the commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_modified: Option<String>,
}

impl DropboxMultipartMeta {
    fn encode(&self) -> String {
        serde_json::to_string(self).expect("DropboxMultipartMeta is always serializable")
    }

    fn decode(s: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(s)
            .map_err(|e| ProviderError::Other(format!("Invalid Dropbox multipart handle: {}", e)))
    }
}

/// The runner uses `preferred_chunk_size` verbatim as the per-part byte
/// length, so the handle simply mirrors the advertised value. Dropbox's
/// concurrent session accepts any chunk size from 1 byte up to 150 MiB,
/// so the 8 MiB hint is the only contract we need to enforce here.
fn dropbox_runner_part_size(total_size: u64) -> u64 {
    if total_size == 0 {
        return 0;
    }
    DROPBOX_MULTIPART_PART_SIZE
}

/// T-DEBT-05 S1-T02c: Dropbox throttles by returning 429 with the hint in
/// the JSON body's `retry_after` field (float seconds). The `Retry-After`
/// header is sometimes present too; we prefer the body field as the
/// authoritative source per Dropbox API docs and fall back to the header
/// when the body cannot be parsed.
fn dropbox_is_rate_limited(status: u16, body: &str) -> bool {
    if status == 429 {
        return true;
    }
    // Dropbox occasionally surfaces throttles as 409 with an explicit error
    // tag. The tag is the authoritative marker.
    body.contains("too_many_requests") || body.contains("too_many_write_operations")
}

/// Dropbox's retry hint for a throttled response: the JSON body's
/// `retry_after` field, else the `Retry-After` header.
fn dropbox_retry_hint(body: &str, retry_header: Option<&str>) -> Option<std::time::Duration> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|json| super::retry_after::parse_retry_after_dropbox_value(&json))
        .or_else(|| retry_header.and_then(super::retry_after::parse_retry_after_seconds))
}

/// Compute the marker substring for a Dropbox rate-limit response, from the
/// hint [`dropbox_retry_hint`] reads.
fn dropbox_retry_marker_tail(
    status: u16,
    body: &str,
    retry_header: Option<&str>,
) -> Option<String> {
    if !dropbox_is_rate_limited(status, body) {
        return None;
    }
    let hint = dropbox_retry_hint(body, retry_header)?;
    Some(crate::transfer_dag::adaptive::embed_retry_after_marker(
        hint.as_secs(),
    ))
}

/// Whether a `files/permanently_delete` refusal says that the Dropbox app the
/// profile signs in with lacks the `files.permanent_delete` permission (#368).
/// Dropbox answers it as plain text ("Your app (ID: ...) is not permitted to
/// access this endpoint because it does not have the required scope ..."), not
/// as the `missing_scope` JSON of a token issued without that scope, and it
/// says nothing about the account's plan, so neither does the reason below.
/// Only that plain-text structure counts: the text opens with the endpoint's
/// own name and states the scope in one sentence, so a JSON answer, or a
/// text that only quotes both phrases somewhere, stays the error it was.
fn permanent_delete_scope_refused(status: u16, body: &str) -> bool {
    status == 400
        && body
            .trim_start()
            .starts_with("Error in call to API function \"files/permanently_delete\":")
        && body.contains(
            "is not permitted to access this endpoint because it does not have the required scope 'files.permanent_delete'",
        )
}

/// The reason given when [`permanent_delete_scope_refused`] holds: the item
/// stays in the Dropbox trash, and what can change that.
const PERMANENT_DELETE_SCOPE_REFUSED: &str = "Dropbox refused to delete it permanently \
     because the Dropbox app this profile signs in with does not have the \
     files.permanent_delete permission. If you manage that app, check on its \
     Permissions tab in the Dropbox App Console whether the permission can be \
     enabled, then reconnect the profile; otherwise ask whoever manages the app. \
     Until then the item stays in the Dropbox trash: it can be deleted from \
     Deleted files on dropbox.com if the account allows permanent deletion, \
     otherwise ask the team admin";

/// #397: retries of one throttled trash request (a revision probe, or the
/// restore call) before its throttle error is returned as it came.
const TRASH_THROTTLE_RETRIES: u32 = 2;
/// #397: total sleep one trash operation (a listing, or a restore) may spend
/// waiting out throttles, shared by all of its requests.
const TRASH_THROTTLE_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Run `call` again while Dropbox throttles it: sleep for its retry hint (else
/// 1 s, then 2 s) out of the operation's shared `budget`, at most
/// [`TRASH_THROTTLE_RETRIES`] times. Past either bound the throttle is
/// returned as it came, so a persistent throttle stays an error and never
/// becomes a falsely complete answer.
async fn retry_trash_throttle<T, F, Fut>(
    budget: &mut std::time::Duration,
    mut call: F,
) -> Result<T, TrashCallError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, TrashCallError>>,
{
    let mut retries = 0;
    loop {
        match call().await {
            Err(refused) if refused.throttled => {
                let delay = refused
                    .retry_after
                    .unwrap_or_else(|| std::time::Duration::from_secs(1 << retries));
                if retries >= TRASH_THROTTLE_RETRIES || delay > *budget {
                    return Err(refused);
                }
                *budget = budget.saturating_sub(delay);
                retries += 1;
                tokio::time::sleep(delay).await;
            }
            result => return result,
        }
    }
}

/// Dropbox file metadata
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct DropboxMetadata {
    #[serde(rename = ".tag")]
    tag: String,
    name: String,
    path_lower: Option<String>,
    path_display: Option<String>,
    id: Option<String>,
    rev: Option<String>,
    #[serde(default)]
    size: u64,
    client_modified: Option<String>,
    server_modified: Option<String>,
    /// Dropbox content hash: SHA-256 over the SHA-256 of each 4 MiB
    /// block, then concatenated. This is NOT a plain file SHA-256, so
    /// it is exposed under a dedicated `dropbox` key and never aliased
    /// to `sha256`.
    #[serde(default)]
    content_hash: Option<String>,
}

/// List folder response
#[derive(Debug, Deserialize)]
struct ListFolderResult {
    entries: Vec<DropboxMetadata>,
    cursor: String,
    has_more: bool,
}

/// A trash call (a revision probe, or the restore) that failed. `throttled`
/// separates "Dropbox refused to answer right now" from every other failure:
/// only a throttle is retried, and for a probe only the other failures may
/// become `trash_kind: "unknown"`, which reads as a property of the entry and,
/// with the folder-restore guard, blocks restore.
#[derive(Debug)]
struct TrashCallError {
    error: ProviderError,
    throttled: bool,
    retry_after: Option<std::time::Duration>,
    /// The request reached Dropbox and no refusal came back (no answer, a
    /// timeout included, or a 2xx answer that could not be read): a change
    /// it asked for may be applied.
    maybe_applied: bool,
}

impl TrashCallError {
    fn hard(error: ProviderError) -> Self {
        Self {
            error,
            throttled: false,
            retry_after: None,
            maybe_applied: false,
        }
    }

    fn maybe_applied(error: ProviderError) -> Self {
        Self {
            maybe_applied: true,
            ..Self::hard(error)
        }
    }
}

/// DeletedMetadata deliberately omits the original entry kind. Only a revision
/// or an explicit `not_file` response can establish it; not_found is NOT a folder.
#[derive(Debug)]
enum TrashRevision {
    Folder,
    File {
        rev: String,
        size: u64,
        deleted_at: Option<String>,
    },
}

fn parse_trash_revision(
    status: reqwest::StatusCode,
    body: &str,
) -> Result<TrashRevision, ProviderError> {
    let json: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| ProviderError::Other("Dropbox returned invalid revision metadata".into()))?;
    if status == reqwest::StatusCode::CONFLICT
        && json.pointer("/error/.tag").and_then(|v| v.as_str()) == Some("path")
        && json.pointer("/error/path/.tag").and_then(|v| v.as_str()) == Some("not_file")
    {
        return Ok(TrashRevision::Folder);
    }
    if !status.is_success() {
        return Err(ProviderError::Other(format!(
            "Dropbox revision lookup failed ({}): {}",
            status,
            sanitize_api_error(body)
        )));
    }
    if json.get("is_deleted").and_then(|v| v.as_bool()) != Some(true) {
        return Err(ProviderError::Other(
            "The Dropbox path is no longer deleted. Refresh the trash before restoring.".into(),
        ));
    }
    let revision = json.get("entries").and_then(|v| v.as_array())
        .and_then(|entries| entries.iter().find(|v| v.get("is_restorable").and_then(|v| v.as_bool()) != Some(false)
            && v.get("rev").and_then(|v| v.as_str()).is_some_and(|rev| !rev.is_empty())))
        .ok_or_else(|| ProviderError::NotFound("No recoverable file revision was returned by Dropbox. Check Deleted files on dropbox.com for recovery options.".into()))?;
    Ok(TrashRevision::File {
        rev: revision["rev"].as_str().unwrap().to_string(),
        size: revision.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        deleted_at: json
            .get("server_deleted")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

/// Dropbox provider configuration
#[derive(Debug, Clone)]
pub struct DropboxConfig {
    pub app_key: String,
    pub app_secret: String,
}

impl DropboxConfig {
    pub fn new(app_key: &str, app_secret: &str) -> Self {
        Self {
            app_key: app_key.to_string(),
            app_secret: app_secret.to_string(),
        }
    }

    #[allow(dead_code)]
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let app_key = config
            .extra
            .get("app_key")
            .or_else(|| config.extra.get("client_id"))
            .ok_or_else(|| ProviderError::Other("Missing app_key".to_string()))?;
        let app_secret = config
            .extra
            .get("app_secret")
            .or_else(|| config.extra.get("client_secret"))
            .ok_or_else(|| ProviderError::Other("Missing app_secret".to_string()))?;

        Ok(Self::new(app_key, app_secret))
    }
}

/// Dropbox Storage Provider
pub struct DropboxProvider {
    config: DropboxConfig,
    oauth_manager: OAuth2Manager,
    client: reqwest::Client,
    connected: bool,
    current_path: String,
    /// Authenticated user email
    account_email: Option<String>,
    account_id: Option<String>,
    root_namespace_id: Option<String>,
    /// Server profile identifier owning these OAuth tokens. Empty when the
    /// caller has not bound a profile (legacy singleton key path). Issue #214.
    profile_id: String,
    /// Test-only content API base. `None` keeps production `CONTENT_BASE`.
    /// Production connect paths never set this.
    #[cfg(test)]
    content_base_override: Option<String>,
    /// Test-only bearer token for local HTTP fixtures (bypasses vault).
    /// Never set on production connect paths; never logged or put in handles.
    #[cfg(test)]
    test_access_token: Option<String>,
    /// Test-only [`TRASH_THROTTLE_BUDGET`] override, so a throttle test does
    /// not sleep through real retry hints.
    #[cfg(test)]
    trash_throttle_budget: Option<std::time::Duration>,
}

impl Clone for DropboxProvider {
    /// Connected transfer worker: reuses the cloneable `reqwest::Client`,
    /// shared [`OAuth2Manager`] (refresh guard + token source), config and
    /// identity without reconnecting. No mutable multipart cursor is shared;
    /// offsets stay derived from the opaque handle + part number.
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            oauth_manager: self.oauth_manager.clone(),
            client: self.client.clone(),
            connected: self.connected,
            current_path: self.current_path.clone(),
            account_email: self.account_email.clone(),
            account_id: self.account_id.clone(),
            root_namespace_id: self.root_namespace_id.clone(),
            profile_id: self.profile_id.clone(),
            #[cfg(test)]
            content_base_override: self.content_base_override.clone(),
            #[cfg(test)]
            test_access_token: self.test_access_token.clone(),
            #[cfg(test)]
            trash_throttle_budget: self.trash_throttle_budget,
        }
    }
}

impl DropboxProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: DropboxConfig) -> Self {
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
            current_path: "".to_string(), // Dropbox root is ""
            account_email: None,
            account_id: None,
            root_namespace_id: None,
            profile_id: String::new(),
            #[cfg(test)]
            content_base_override: None,
            #[cfg(test)]
            test_access_token: None,
            #[cfg(test)]
            trash_throttle_budget: None,
        }
    }

    fn apply_current_account_response(&mut self, body: &serde_json::Value) {
        if let Some(email) = body["email"].as_str() {
            self.account_email = Some(email.to_string());
        }
        self.account_id = body["account_id"].as_str().map(str::to_string);
        self.root_namespace_id = body["root_info"]["root_namespace_id"]
            .as_str()
            .map(str::to_string);
    }

    fn resume_account(&self) -> Option<String> {
        self.sync_namespace_identity()
            .or_else(|| self.account_email.clone())
    }

    /// Sleep budget of one trash operation, see [`retry_trash_throttle`].
    fn trash_throttle_budget(&self) -> std::time::Duration {
        #[cfg(test)]
        if let Some(budget) = self.trash_throttle_budget {
            return budget;
        }
        TRASH_THROTTLE_BUDGET
    }

    /// Connected worker for unit tests (no network). Production clones use
    /// [`StorageProvider::clone_for_transfer`] after a real `connect`.
    #[cfg(test)]
    fn connected_for_test(config: DropboxConfig) -> Self {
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

    /// Get OAuth config
    fn oauth_config(&self) -> OAuthConfig {
        OAuthConfig::dropbox(&self.config.app_key, &self.config.app_secret)
            .with_profile_id(&self.profile_id)
    }

    /// Content API base (`content.dropboxapi.com/2` in production).
    fn content_api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(ref base) = self.content_base_override {
            return base.as_str();
        }
        CONTENT_BASE
    }

    /// Get authorization header
    async fn auth_header(&self) -> Result<HeaderValue, ProviderError> {
        use secrecy::ExposeSecret;
        #[cfg(test)]
        if let Some(ref tok) = self.test_access_token {
            return HeaderValue::from_str(&format!("Bearer {tok}"))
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
            .has_tokens(OAuthProvider::Dropbox, &self.profile_id)
    }

    /// `path` in the user's own form, absolute: relative to the current
    /// folder unless it starts with `/`, and not yet encoded.
    fn absolute_user_path(&self, path: &str) -> String {
        let joined = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path, path)
        };
        format!("/{}", joined.trim_matches('/'))
    }

    /// `path` as Dropbox names it: [`Self::absolute_user_path`], encoded.
    fn absolute_path(&self, path: &str) -> String {
        self.normalize_path(&self.absolute_user_path(path))
    }

    /// Normalize path for Dropbox API (empty string = root, paths start with /).
    ///
    /// This is the single chokepoint through which every outgoing remote path
    /// passes, so it is also where we apply the reversible restricted-character
    /// encoding (Box/Dropbox/Jottacloud/OpenDrive store names a provider's API
    /// would otherwise reject). Internal `current_path` stays in the user's
    /// original form; only the string actually sent to the API is encoded here,
    /// and [`Self::to_remote_entry`] decodes names on the way back.
    fn normalize_path(&self, path: &str) -> String {
        let path = path.trim_matches('/');
        let normalized = if path.is_empty() {
            "".to_string()
        } else {
            format!("/{}", path)
        };
        crate::restricted_chars::encode_path(ProviderType::Dropbox, &normalized)
    }

    /// Convert Dropbox metadata to RemoteEntry
    fn to_remote_entry(&self, meta: &DropboxMetadata) -> RemoteEntry {
        let is_dir = meta.tag == "folder";
        // Decode the encoded forms stored on the provider back to the user's
        // original name/path for display (inverse of `normalize_path`).
        let name = crate::restricted_chars::decode_leaf(ProviderType::Dropbox, &meta.name);
        let raw_path = meta
            .path_display
            .clone()
            .unwrap_or_else(|| meta.path_lower.clone().unwrap_or_default());
        let path = crate::restricted_chars::decode_path(ProviderType::Dropbox, &raw_path);

        let mut metadata = HashMap::new();
        if let Some(ref rev) = meta.rev {
            metadata.insert("rev".to_string(), rev.clone());
        }
        if !is_dir {
            if let Some(ref h) = meta.content_hash {
                metadata.insert("dropbox".to_string(), h.to_ascii_lowercase());
            }
        }

        RemoteEntry {
            name,
            path,
            is_dir,
            size: meta.size,
            // The file's own date, which an upload sets; the server's is when
            // Dropbox stored it.
            modified: meta
                .client_modified
                .clone()
                .or_else(|| meta.server_modified.clone()),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata,
        }
    }

    /// Make API call with RPC style
    async fn rpc_call<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        body: &serde_json::Value,
    ) -> Result<T, ProviderError> {
        self.rpc_call_classified(endpoint, body)
            .await
            .map_err(|failed| failed.error)
    }

    /// [`Self::rpc_call`], keeping a throttle apart from every other failure
    /// so a trash operation can retry it.
    async fn rpc_call_classified<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        body: &serde_json::Value,
    ) -> Result<T, TrashCallError> {
        let url = format!("{}/{}", self.rpc_api_base(), endpoint);
        let auth = self.auth_header().await.map_err(TrashCallError::hard)?;
        // Reading the token can renew it over the network.
        super::copy_stop::stop_if_requested().map_err(TrashCallError::hard)?;

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| {
                let sent = !e.is_connect();
                let error = crate::providers::http_send_error(e, |e| {
                    ProviderError::ConnectionFailed(e.without_url().to_string())
                });
                if sent {
                    TrashCallError::maybe_applied(error)
                } else {
                    TrashCallError::hard(error)
                }
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_header = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let text = response.text().await.unwrap_or_default();

            // Check for path not found error
            if text.contains("path/not_found") {
                return Err(TrashCallError::hard(ProviderError::NotFound(
                    sanitize_api_error(&text),
                )));
            }

            let mut msg = format!("API error {}: {}", status, sanitize_api_error(&text));
            if let Some(tail) =
                dropbox_retry_marker_tail(status.as_u16(), &text, retry_header.as_deref())
            {
                msg.push_str(&tail);
            }
            return Err(TrashCallError {
                error: ProviderError::Other(msg),
                throttled: dropbox_is_rate_limited(status.as_u16(), &text),
                retry_after: dropbox_retry_hint(&text, retry_header.as_deref()),
                // A gateway that gave up says nothing of the change behind it.
                maybe_applied: (502..=504).contains(&status.as_u16()),
            });
        }

        response.json().await.map_err(|e| {
            TrashCallError::maybe_applied(crate::providers::http_send_error(e, |e| {
                ProviderError::Other(format!("Parse error: {}", e.without_url()))
            }))
        })
    }

    /// Revision `rev` of the file at `full_path`, read by itself
    /// (`files/get_metadata` of `rev:<rev>`), for a restore of a revision
    /// the capped listing left out. `None` when Dropbox holds no such
    /// revision, or holds it for another file.
    async fn revision_outside_the_listing(
        &mut self,
        full_path: &str,
        rev: &str,
    ) -> Result<Option<super::FileVersion>, ProviderError> {
        let revision: DropboxMetadata = match self
            .version_metadata(&serde_json::json!({ "path": format!("rev:{rev}") }))
            .await
        {
            Ok(revision) => revision,
            Err(ProviderError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let file: DropboxMetadata = self
            .version_metadata(&serde_json::json!({ "path": full_path, "include_deleted": true }))
            .await?;
        // A live file is matched by its id, a deleted one (which has none)
        // by its path.
        let of_this_file = match (&file.id, &revision.id) {
            (Some(file), Some(of)) => file == of,
            (None, _) => revision
                .path_lower
                .as_deref()
                .is_some_and(|p| p == full_path.to_lowercase()),
            (Some(_), None) => false,
        };
        if revision.tag != "file" || revision.rev.as_deref() != Some(rev) || !of_this_file {
            return Ok(None);
        }
        Ok(Some(super::FileVersion {
            id: rev.to_string(),
            modified: revision.server_modified,
            size: revision.size,
            modified_by: None,
            deleted: false,
        }))
    }

    /// One `files/list_revisions` answer to `request`, as text.
    async fn list_revisions_page(
        &self,
        request: &serde_json::Value,
    ) -> Result<String, ProviderError> {
        let url = format!("{}/files/list_revisions", self.rpc_api_base());
        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(request.to_string())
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
        super::version_listing_text(response).await
    }

    /// The path-mode history whose first answer is `first`, with every
    /// later page asked `before_rev` the last revision read, as one answer
    /// (`entries` of all pages, the rest of the first). A page that names
    /// no revision to go on from, or one already asked, is an incomplete
    /// history.
    async fn revisions_before(
        &self,
        full_path: &str,
        first: String,
        budget: &mut super::VersionListingBudget,
    ) -> Result<String, ProviderError> {
        let parse = |body: &str| {
            serde_json::from_str::<serde_json::Value>(body).map_err(|e| {
                ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
            })
        };
        // Each page states its `entries` and `has_more`: a page that lacks
        // either is not the end of the history, it is an answer that does
        // not say where the history ends.
        let fields = |page: &serde_json::Value| {
            match (
            page["entries"].as_array(),
            page["has_more"].as_bool(),
        ) {
            (Some(entries), Some(has_more)) => Ok((entries.clone(), has_more)),
            _ => Err(ProviderError::ParseError(format!(
                "A revisions page of {full_path} came without its entries or has_more: the history may be incomplete"
            ))),
        }
        };
        let mut answer = parse(&first)?;
        let (mut entries, has_more) = fields(&answer)?;
        if !has_more {
            return Ok(first);
        }
        let mut asked = std::collections::HashSet::new();
        let mut pages = 1;
        loop {
            let before = entries
                .last()
                .and_then(|entry| entry["rev"].as_str())
                .map(str::to_string)
                .filter(|rev| asked.insert(rev.clone()))
                .ok_or_else(|| {
                    ProviderError::ParseError(format!(
                        "The revisions of {full_path} said more follow but named none to go on from"
                    ))
                })?;
            if pages >= super::VERSION_LISTING_MAX_PAGES {
                return Err(super::version_listing_too_long(full_path));
            }
            let request =
                serde_json::json!({ "path": full_path, "limit": 100, "before_rev": before });
            let body = self.list_revisions_page(&request).await?;
            budget.count(body.len(), full_path)?;
            pages += 1;
            let (page_entries, has_more) = fields(&parse(&body)?)?;
            entries.extend(page_entries);
            if !has_more {
                break;
            }
        }
        answer["entries"] = serde_json::Value::Array(entries);
        answer["has_more"] = serde_json::Value::Bool(false);
        Ok(answer.to_string())
    }

    /// `files/get_metadata` for the version paths, read up to the listing
    /// cap like the revision list it is combined with: an endless answer
    /// ends in an error, not in memory growth.
    async fn version_metadata(
        &self,
        arg: &serde_json::Value,
    ) -> Result<DropboxMetadata, ProviderError> {
        let response = self
            .client
            .post(format!("{}/files/get_metadata", self.rpc_api_base()))
            .header(AUTHORIZATION, self.auth_header().await?)
            .header(CONTENT_TYPE, "application/json")
            .body(arg.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        let status = response.status();
        let text = super::version_listing_text(response).await;
        if !status.is_success() {
            let text = text.unwrap_or_default();
            if text.contains("path/not_found") {
                return Err(ProviderError::NotFound(sanitize_api_error(&text)));
            }
            return Err(ProviderError::Other(format!(
                "API error {}: {}",
                status,
                sanitize_api_error(&text)
            )));
        }
        serde_json::from_str(&text?).map_err(|e| {
            ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
        })
    }

    /// The Dropbox path of `path` for a shared-link call.
    fn share_path(&self, path: &str) -> String {
        if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        }
    }

    /// The shared links of the item at `full_path` itself. Without
    /// `direct_only`, Dropbox also lists the links of every folder above it,
    /// so the first link of a file could be its folder's: revoking the
    /// file's link revoked the folder's, and a new link for the file came
    /// back as the folder's.
    async fn direct_shared_links(
        &self,
        full_path: &str,
    ) -> Result<Vec<DropboxSharedLink>, ProviderError> {
        // The root is no item: an empty path is how Dropbox is asked for
        // every link of the account.
        refuse_root_share(full_path)?;
        let body = serde_json::json!({ "path": full_path, "direct_only": true });
        let url = format!("{}/sharing/list_shared_links", self.rpc_api_base());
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
            // The status and Dropbox's error tag only: a refused listing can
            // hold link URLs, whose `rlkey` opens the file.
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Failed to list share links: {} ({})",
                status,
                dropbox_error_tag(&text)
            )));
        }
        #[derive(Deserialize)]
        struct ListResult {
            links: Vec<DropboxSharedLink>,
            // Required: a listing that does not say it is whole is not.
            has_more: bool,
        }
        let result: ListResult = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Failed to parse response: {}", e)))?;
        // A part of the links cannot say which one is the only one, nor that
        // all were revoked.
        if result.has_more {
            return Err(ProviderError::Other(
                "Dropbox listed the item's shared links only in part, so none is picked"
                    .to_string(),
            ));
        }
        Ok(result.links)
    }

    async fn revoke_shared_link(&self, link_url: &str) -> Result<(), ProviderError> {
        let body = serde_json::json!({ "url": link_url });
        let url = format!("{}/sharing/revoke_shared_link", self.rpc_api_base());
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
                "Failed to revoke share link: {}",
                dropbox_reply_shown(&text, &[link_url.to_string()])
            )));
        }
        Ok(())
    }

    /// The link a `shared_link_already_exists` answer is about: the one
    /// the answer names, or else the file's only direct link with the access
    /// asked for. Its access must be stated, by the answer or by the file's
    /// listed row for that URL: Dropbox does not change the access of an
    /// existing link, so one of another or of an unknown level is not
    /// handed out. Several candidates are an error: the pick would follow
    /// the listing's order.
    async fn conflicting_link(
        &self,
        full_path: &str,
        conflict: &serde_json::Value,
        access: &str,
    ) -> Result<DropboxSharedLink, ProviderError> {
        let named = conflict
            .pointer("/error/shared_link_already_exists/metadata")
            .cloned()
            .and_then(|metadata| serde_json::from_value::<DropboxSharedLink>(metadata).ok());
        let link = match named {
            Some(link) if link.access_level().is_some() => link,
            named => {
                let links = self.direct_shared_links(full_path).await?;
                if let Some(named) = named {
                    links
                        .into_iter()
                        .find(|listed| listed.url == named.url)
                        .unwrap_or(named)
                } else {
                    let other = links
                        .iter()
                        .find_map(|link| link.access_level())
                        .map(str::to_string);
                    let listed = links.len();
                    // A row of unstated access may be one with the access
                    // asked for: then the only exact row is not the only
                    // candidate.
                    let unstated = links.iter().any(|link| link.access_level().is_none());
                    let mut exact: Vec<DropboxSharedLink> = links
                        .into_iter()
                        .filter(|link| link.access_level() == Some(access))
                        .collect();
                    match (exact.len(), other) {
                        (1, _) if !unstated => exact.remove(0),
                        // None states the level asked, and one states none:
                        // that one may be it, so no other link is blamed.
                        (0, _) if unstated => return Err(dropbox_unstated_access()),
                        (0, Some(level)) => return Err(dropbox_other_access(&level)),
                        (0, None) if listed == 0 => {
                            return Err(ProviderError::Other(
                                "Dropbox reports a shared link for the file but lists none"
                                    .to_string(),
                            ))
                        }
                        (0, None) => return Err(dropbox_unstated_access()),
                        _ => {
                            return Err(ProviderError::Other(
                                "The file has several shared links that could be the one asked for; change the one meant in Dropbox, or revoke them and create the link again".to_string(),
                            ))
                        }
                    }
                }
            }
        };
        match link.access_level() {
            Some(level) if level == access => Ok(link),
            Some(level) => Err(dropbox_other_access(level)),
            None => Err(dropbox_unstated_access()),
        }
    }

    /// `link` as it carries what was asked. What the answer states counts
    /// first: an access other than asked, or a password it says is off, is
    /// final. What it leaves out (the access, the protection, the expiry) is
    /// read from the file's listed row for the same URL. `Err` names what is
    /// not confirmed: an access other than asked or not stated, a password
    /// not confirmed, an expiry absent, past, or later than the one sent.
    async fn confirmed_link(
        &self,
        link: DropboxSharedLink,
        full_path: &str,
        access: &str,
        password: bool,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<DropboxSharedLink, &'static str> {
        if link.access_level().is_some_and(|level| level != access) {
            return Err("the access asked for");
        }
        if password && link.password_protected() == Some(false) {
            return Err("the password");
        }
        let unstated = link.access_level().is_none()
            || (password && link.password_protected().is_none())
            || (deadline.is_some() && link.expires.is_none());
        let row = if unstated {
            self.direct_shared_links(full_path)
                .await
                .ok()
                .and_then(|links| links.into_iter().find(|listed| listed.url == link.url))
        } else {
            None
        };
        // The listing fills in only what the answer left out: a setting both
        // state must agree, or the link would be accepted on two different
        // views of it (a password stated on by one, off by the other).
        if let Some(row) = &row {
            let differs = matches!(
                (link.access_level(), row.access_level()),
                (Some(a), Some(b)) if a != b
            ) || matches!(
                (link.password_protected(), row.password_protected()),
                (Some(a), Some(b)) if a != b
            ) || matches!((&link.expires, &row.expires), (Some(a), Some(b)) if a != b);
            if differs {
                return Err("settings its two answers agree on");
            }
        }
        let level = link
            .access_level()
            .or_else(|| row.as_ref().and_then(|row| row.access_level()));
        match level {
            Some(level) if level == access => {}
            Some(_) => return Err("the access asked for"),
            // Dropbox declares the level optional. Unstated, a link asked
            // for as `viewer`, the least access a link has, is not refused
            // for the absence alone; edit access is handed out only when
            // Dropbox states it.
            None if access == "viewer" => {}
            None => return Err("a stated access level"),
        }
        // The password and the expiry are read from one answer: when the
        // listing has to fill in either, both come from the listed row, so a
        // password stated by the first answer is never paired with an expiry
        // only the listing states (or the other way round).
        let filled = (password && link.password_protected().is_none())
            || (deadline.is_some() && link.expires.is_none());
        let (protected, expires) = match &row {
            Some(row) if filled => (row.password_protected(), row.expires.clone()),
            _ => (link.password_protected(), link.expires.clone()),
        };
        if password && protected != Some(true) {
            return Err("the password");
        }
        if let Some(deadline) = deadline {
            let now = chrono::Utc::now();
            let kept = expires
                .as_deref()
                .and_then(|expires| chrono::DateTime::parse_from_rfc3339(expires).ok())
                .map(|expires| expires.with_timezone(&chrono::Utc))
                .is_some_and(|expires| expires > now && expires <= deadline);
            if !kept {
                return Err("the expiry");
            }
        }
        Ok(DropboxSharedLink { expires, ..link })
    }

    fn rpc_api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(ref base) = self.content_base_override {
            return base;
        }
        API_BASE
    }

    async fn trash_revision(&self, path: &str) -> Result<TrashRevision, TrashCallError> {
        let auth = self.auth_header().await.map_err(TrashCallError::hard)?;
        let response = self
            .client
            .post(format!("{}/files/list_revisions", self.rpc_api_base()))
            .header(AUTHORIZATION, auth)
            .json(&serde_json::json!({
                "path": self.normalize_path(path), "mode": "path", "limit": 100,
                "include_restorable_info": true
            }))
            .send()
            .await
            .map_err(|e| {
                TrashCallError::hard(crate::providers::http_send_error(e, |e| {
                    ProviderError::ConnectionFailed(e.to_string())
                }))
            })?;
        let status = response.status();
        let retry_header = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let body = response.text().await.map_err(|e| {
            TrashCallError::hard(crate::providers::http_send_error(e, |e| {
                ProviderError::Other(e.to_string())
            }))
        })?;
        // The throttle test is `dropbox_is_rate_limited`, not the presence of a
        // retry marker: Dropbox can answer 429 with no `retry_after` anywhere,
        // and that is still a throttle.
        if dropbox_is_rate_limited(status.as_u16(), &body) {
            let mut msg = format!(
                "Dropbox throttled the revision lookup ({}): {}",
                status,
                sanitize_api_error(&body)
            );
            if let Some(tail) =
                dropbox_retry_marker_tail(status.as_u16(), &body, retry_header.as_deref())
            {
                msg.push_str(&tail);
            }
            return Err(TrashCallError {
                error: ProviderError::Other(msg),
                throttled: true,
                retry_after: dropbox_retry_hint(&body, retry_header.as_deref()),
                maybe_applied: false,
            });
        }
        parse_trash_revision(status, &body).map_err(TrashCallError::hard)
    }

    /// List deleted files in a folder (includes deleted entries)
    #[allow(dead_code)]
    pub async fn list_deleted(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let norm_path = self.normalize_path(path);

        let body = serde_json::json!({
            "path": norm_path,
            "recursive": false,
            "include_deleted": true,
            "include_has_explicit_shared_members": false,
            "include_mounted_folders": true
        });

        let mut result: ListFolderResult = self.rpc_call("files/list_folder", &body).await?;
        let mut all_entries = result.entries;

        while result.has_more {
            let continue_body = serde_json::json!({
                "cursor": result.cursor
            });
            result = self
                .rpc_call("files/list_folder/continue", &continue_body)
                .await?;
            all_entries.extend(result.entries);
        }

        // Filter to only deleted entries
        let deleted: Vec<RemoteEntry> = all_entries
            .iter()
            .filter(|e| e.tag == "deleted")
            .map(|e| self.to_remote_entry(e))
            .collect();

        // #397: serialize revision probes so one trash listing cannot burst four
        // requests into the same account limit. Retry only the refused lookup,
        // keeping earlier rows, with a shared wait budget for the entire listing.
        let mut wait_budget = self.trash_throttle_budget();
        let mut enriched = Vec::with_capacity(deleted.len());
        for mut entry in deleted {
            let path = entry.path.clone();
            let revision =
                match retry_trash_throttle(&mut wait_budget, || self.trash_revision(&path)).await {
                    Err(refused) if refused.throttled => return Err(refused.error),
                    other => other,
                };
            match revision {
                Ok(TrashRevision::Folder) => {
                    entry.is_dir = true;
                    entry.metadata.insert("trash_kind".into(), "folder".into());
                }
                Ok(TrashRevision::File {
                    rev,
                    size,
                    deleted_at,
                }) => {
                    entry.size = size;
                    entry.modified = deleted_at;
                    entry.metadata.insert("rev".into(), rev);
                    entry.metadata.insert("trash_kind".into(), "file".into());
                }
                Err(_) => {
                    entry.metadata.insert("trash_kind".into(), "unknown".into());
                }
            }
            enriched.push(entry);
        }
        let deleted = enriched;

        info!("Listed {} deleted entries in {}", deleted.len(), path);
        Ok(deleted)
    }

    /// Revalidate the tombstone before restoring. A stale listing must not roll
    /// back a live file, and an expired latest revision must not mask a usable one.
    pub async fn restore_file(&mut self, path: &str, _rev: &str) -> Result<(), ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        // trash_revision normalizes paths itself: pass the decoded absolute path
        // rather than encoding restricted characters twice.
        let lookup_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path, path)
        };
        // #397: restoring right after a large listing is when Dropbox throttles,
        // so the lookup and the restore retry under the listing's bounded policy.
        let mut wait_budget = self.trash_throttle_budget();
        let revision = retry_trash_throttle(&mut wait_budget, || self.trash_revision(&lookup_path))
            .await
            .map_err(|failed| failed.error)?;
        let effective_rev = match revision {
            TrashRevision::File { rev, .. } => rev,
            TrashRevision::Folder => return Err(ProviderError::Other("Dropbox's restore API restores file revisions, not folders. Restore this folder from Deleted files on dropbox.com.".into())),
        };

        let body = serde_json::json!({
            "path": full_path,
            "rev": effective_rev
        });

        let _: serde_json::Value = retry_trash_throttle(&mut wait_budget, || {
            self.rpc_call_classified("files/restore", &body)
        })
        .await
        .map_err(|failed| failed.error)?;

        info!("Restored {} to revision {}", path, effective_rev);
        Ok(())
    }

    /// Permanently delete a file (cannot be undone)
    #[allow(dead_code)]
    pub async fn permanent_delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        let body = serde_json::json!({
            "path": full_path
        });

        let url = format!("{}/files/permanently_delete", self.rpc_api_base());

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
            let status = response.status();
            let retry_header = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let text = response.text().await.unwrap_or_default();
            let sanitized = sanitize_api_error(&text);
            if permanent_delete_scope_refused(status.as_u16(), &text) {
                return Err(ProviderError::NotSupported(
                    PERMANENT_DELETE_SCOPE_REFUSED.to_string(),
                ));
            }
            // Surface the missing-scope case explicitly: tokens issued before
            // we added `files.permanent_delete` to the OAuth scope set will
            // fail here. The user has to disconnect and reconnect once to
            // refresh permissions.
            if text.contains("missing_scope") && text.contains("files.permanent_delete") {
                return Err(ProviderError::Other(
                    "Dropbox token missing 'files.permanent_delete' scope. \
                     Disconnect and reconnect Dropbox once to refresh \
                     permissions, then retry."
                        .to_string(),
                ));
            }
            let mut msg = format!("Permanent delete failed {}: {}", status, sanitized);
            if let Some(tail) =
                dropbox_retry_marker_tail(status.as_u16(), &text, retry_header.as_deref())
            {
                msg.push_str(&tail);
            }
            return Err(ProviderError::Other(msg));
        }

        info!("Permanently deleted: {}", path);
        Ok(())
    }

    /// Return the Dropbox account tier tag: "basic", "pro", or "business".
    ///
    /// `files/permanently_delete` (and therefore the Permanent Delete / Empty
    /// Trash actions) is only available for Dropbox Business apps, so the GUI
    /// uses this to enable those actions for `business` accounts and show a
    /// premium notice for `basic` / `pro` personal accounts. On any parse
    /// failure it returns "basic" (the safe, purge-disabled default).
    pub async fn account_type(&self) -> Result<String, ProviderError> {
        let url = format!("{}/users/get_current_account", API_BASE);
        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "get_current_account failed {}: {}",
                status,
                sanitize_api_error(&text)
            )));
        }

        let body = response
            .json::<serde_json::Value>()
            .await
            .map_http_err(|e| ProviderError::Other(sanitize_api_error(&e.to_string())))?;
        Ok(body["account_type"][".tag"]
            .as_str()
            .unwrap_or("basic")
            .to_string())
    }

    /// List folder with pagination
    async fn list_folder_all(&self, path: &str) -> Result<Vec<DropboxMetadata>, ProviderError> {
        let path = self.normalize_path(path);

        let body = serde_json::json!({
            "path": path,
            "recursive": false,
            "include_deleted": false,
            "include_has_explicit_shared_members": false,
            "include_mounted_folders": true
        });

        let mut result: ListFolderResult = self.rpc_call("files/list_folder", &body).await?;
        let mut all_entries = result.entries;

        while result.has_more {
            let continue_body = serde_json::json!({
                "cursor": result.cursor
            });
            result = self
                .rpc_call("files/list_folder/continue", &continue_body)
                .await?;
            all_entries.extend(result.entries);
        }

        Ok(all_entries)
    }
}

#[async_trait]
impl StorageProvider for DropboxProvider {
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        self.oauth_manager
            .sync_owner_identity(&self.oauth_config())
            .map(Some)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Dropbox
    }

    fn display_name(&self) -> String {
        "Dropbox".to_string()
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
            .then(|| serde_json::json!([account_id, self.root_namespace_id.as_deref()]).to_string())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.root_namespace_id = None;
        self.account_email = None;
        if !self.is_authenticated() {
            return Err(ProviderError::AuthenticationFailed(
                "Not authenticated. Call start_auth() first.".to_string(),
            ));
        }

        // Validate by getting account info
        let url = format!("{}/users/get_current_account", API_BASE);

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            info!("Dropbox auth failed: HTTP {} - {}", status, body);
            return Err(ProviderError::AuthenticationFailed(format!(
                "Invalid token (HTTP {})",
                status
            )));
        }

        if let Ok(body) = response.json::<serde_json::Value>().await {
            self.apply_current_account_response(&body);
        }

        self.connected = true;
        self.current_path = "".to_string();

        info!("Connected to Dropbox");
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.root_namespace_id = None;
        info!("Disconnected from Dropbox");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let list_path = if path == "." || path.is_empty() {
            self.current_path.clone()
        } else if path.starts_with('/') {
            path.trim_matches('/').to_string()
        } else {
            format!("{}/{}", self.current_path.trim_matches('/'), path)
        };

        let entries = self.list_folder_all(&list_path).await?;
        Ok(entries.iter().map(|e| self.to_remote_entry(e)).collect())
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        if self.current_path.is_empty() {
            Ok("/".to_string())
        } else {
            Ok(format!("/{}", self.current_path))
        }
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let new_path = if path.starts_with('/') {
            path.trim_matches('/').to_string()
        } else if path == ".." {
            let mut parts: Vec<&str> = self
                .current_path
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            parts.pop();
            parts.join("/")
        } else if self.current_path.is_empty() {
            path.to_string()
        } else {
            format!("{}/{}", self.current_path, path)
        };

        // Verify path exists (skip for root)
        if !new_path.is_empty() {
            let db_path = self.normalize_path(&new_path);
            let body = serde_json::json!({
                "path": db_path
            });

            let meta: DropboxMetadata = self.rpc_call("files/get_metadata", &body).await?;
            if meta.tag != "folder" {
                return Err(ProviderError::InvalidPath(format!(
                    "{} is not a folder",
                    path
                )));
            }
        }

        self.current_path = new_path;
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

        let path = self.normalize_path(remote_path);

        let arg = serde_json::json!({
            "path": path
        });

        let url = format!("{}/files/download", CONTENT_BASE);

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header("Dropbox-API-Arg", arg.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            if text.contains("path/not_found") {
                return Err(ProviderError::NotFound(sanitize_api_error(&text)));
            }
            return Err(ProviderError::Other(format!(
                "Download failed: {}",
                sanitize_api_error(&text)
            )));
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
        let path = self.normalize_path(remote_path);
        let arg = serde_json::json!({ "path": path });
        let url = format!("{}/files/download", CONTENT_BASE);
        let auth = self.auth_header().await?;
        let arg_str = arg.to_string();
        let account = self.resume_account();

        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "dropbox",
                CONTENT_BASE,
                &super::atomic_write::ResumeSource::account(&self.profile_id, account.as_deref()),
                &path,
            ),
            |range_header| {
                let mut req = self
                    .client
                    .post(&url)
                    .header(AUTHORIZATION, auth.clone())
                    .header("Dropbox-API-Arg", &arg_str);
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
        let path = self.normalize_path(remote_path);

        let arg = serde_json::json!({
            "path": path
        });

        let url = format!("{}/files/download", CONTENT_BASE);

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header("Dropbox-API-Arg", arg.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            if text.contains("path/not_found") {
                return Err(ProviderError::NotFound(sanitize_api_error(&text)));
            }
            return Err(ProviderError::Other(format!(
                "Download failed: {}",
                sanitize_api_error(&text)
            )));
        }

        // H2: Size-limited download to prevent OOM on large files
        super::response_bytes_with_limit(response, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    /// Upload `local_path` to `remote_path`. Up to 150 MB the file goes in one
    /// `files/upload` request; above it, an upload session appends 128 MB chunks
    /// read in order and `upload_session/finish` publishes the file. The
    /// session path checks that the local file kept its size and modification
    /// time before it finishes, so a file rewritten during the read is refused
    /// instead of published as a mixture.
    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        use tokio::io::AsyncReadExt;

        let path = self.normalize_path(remote_path);
        // The size the session is cut to and the size the check before
        // `finish` compares against come from one observation of the file.
        let source = super::upload_source::UploadSource::observe(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Metadata error: {}", e)))?;
        let file_size = source.size();

        const UPLOAD_SESSION_THRESHOLD: u64 = 150 * 1024 * 1024; // 150MB

        if file_size > UPLOAD_SESSION_THRESHOLD {
            // Each appended chunk moves the bar; 100 percent waits for the
            // session's finish (see `UploadProgress`).
            let progress = super::upload_progress::UploadProgress::new(on_progress, file_size);
            // Upload session for large files: read chunks from file, not all in memory
            const CHUNK_SIZE: u64 = 128 * 1024 * 1024; // 128MB
            let mut file = tokio::fs::File::open(local_path)
                .await
                .map_err(|e| ProviderError::Other(format!("Open error: {}", e)))?;

            // Step 1: Start upload session with first chunk
            let first_chunk_size = std::cmp::min(CHUNK_SIZE, file_size) as usize;
            let mut first_chunk = vec![0u8; first_chunk_size];
            file.read_exact(&mut first_chunk)
                .await
                .map_err(|e| ProviderError::Other(format!("Read error: {}", e)))?;

            let start_url = format!("{}/files/upload_session/start", self.content_api_base());
            let start_arg = serde_json::json!({
                "close": first_chunk_size as u64 >= file_size
            });

            let start_resp = self
                .client
                .post(&start_url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .header(CONTENT_TYPE, "application/octet-stream")
                .header("Dropbox-API-Arg", start_arg.to_string())
                .body(first_chunk)
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !start_resp.status().is_success() {
                let text = start_resp.text().await.unwrap_or_default();
                return Err(ProviderError::Other(format!(
                    "Upload session start failed: {}",
                    session_error_text(&text)
                )));
            }

            #[derive(Deserialize)]
            struct SessionStart {
                session_id: String,
            }
            let session: SessionStart = start_resp
                .json()
                .await
                .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

            progress.report(first_chunk_size as u64);

            // Step 2: Append remaining chunks (read from file, not memory)
            let mut offset = first_chunk_size as u64;
            while offset < file_size {
                let chunk_size = std::cmp::min(CHUNK_SIZE, file_size - offset) as usize;
                let mut chunk = vec![0u8; chunk_size];
                file.read_exact(&mut chunk)
                    .await
                    .map_err(|e| ProviderError::Other(format!("Read error: {}", e)))?;
                let is_last = offset + chunk_size as u64 >= file_size;

                let append_url =
                    format!("{}/files/upload_session/append_v2", self.content_api_base());
                let append_arg = serde_json::json!({
                    "cursor": {
                        "session_id": session.session_id,
                        "offset": offset
                    },
                    "close": is_last
                });

                let append_resp = self
                    .client
                    .post(&append_url)
                    .header(AUTHORIZATION, self.auth_header().await?)
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .header("Dropbox-API-Arg", append_arg.to_string())
                    .body(chunk)
                    .send()
                    .await
                    .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

                if !append_resp.status().is_success() {
                    let text = append_resp.text().await.unwrap_or_default();
                    return Err(ProviderError::Other(format!(
                        "Upload session append failed: {}",
                        session_error_text(&text)
                    )));
                }

                offset += chunk_size as u64;

                progress.report(offset);
            }

            // The chunks were read from one version of the file, or the finish
            // would publish a mixture; an unfinished session expires on its own.
            source.ensure_unchanged("Dropbox upload session").await?;

            // Step 3: Finish session
            let finish_url = format!("{}/files/upload_session/finish", self.content_api_base());
            let finish_arg = serde_json::json!({
                "cursor": {
                    "session_id": session.session_id,
                    "offset": file_size
                },
                "commit": commit_arg(&path, source.modified_rfc3339().as_deref())
            });

            let finish_resp = self
                .client
                .post(&finish_url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .header(CONTENT_TYPE, "application/octet-stream")
                .header("Dropbox-API-Arg", finish_arg.to_string())
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !finish_resp.status().is_success() {
                let text = finish_resp.text().await.unwrap_or_default();
                return Err(ProviderError::Other(format!(
                    "Upload session finish failed: {}",
                    session_error_text(&text)
                )));
            }
            progress.complete();
        } else {
            // Simple upload: stream file content without loading into memory.
            // The body reports the bytes as they go out; 100 percent waits
            // for Dropbox's answer (see `UploadProgress`).
            let progress = super::upload_progress::UploadProgress::new(on_progress, file_size);
            progress.start();
            let file = tokio::fs::File::open(local_path)
                .await
                .map_err(|e| ProviderError::Other(format!("Open error: {}", e)))?;
            let body = progress.file_body(file);

            let arg = commit_arg(&path, source.modified_rfc3339().as_deref());

            let url = format!("{}/files/upload", self.content_api_base());

            let response = self
                .client
                .post(&url)
                .header(AUTHORIZATION, self.auth_header().await?)
                .header(CONTENT_TYPE, "application/octet-stream")
                .header("Dropbox-API-Arg", arg.to_string())
                .header("Content-Length", file_size.to_string())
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
            progress.complete();
        }

        info!("Uploaded {} to {}", local_path, remote_path);
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        let body = serde_json::json!({
            "path": full_path,
            "autorename": false
        });

        let _: serde_json::Value = self.rpc_call("files/create_folder_v2", &body).await?;

        info!("Created folder: {}", path);
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        let body = serde_json::json!({
            "path": full_path
        });

        let _: serde_json::Value = self.rpc_call("files/delete_v2", &body).await?;

        info!("Deleted: {}", path);
        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        self.refuse_non_empty_dir(path).await?;
        self.delete(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // Dropbox delete removes folders with contents
        self.delete(path).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        self.permanent_delete(path).await.map(|_| true)
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_path = self.absolute_path(from);
        let to_path = self.absolute_path(to);

        if from_path == to_path {
            return Ok(());
        }

        let body = serde_json::json!({
            "from_path": from_path,
            "to_path": to_path
        });

        // Dropbox refuses a taken destination itself (409 `to/conflict/file`
        // or `to/conflict/folder`): that is the AlreadyExists sync and
        // `mkdir -p` handle. `to/conflict/file_ancestor` is a file where a
        // parent folder should be, not a taken name.
        let _: serde_json::Value = match self.rpc_call("files/move_v2", &body).await {
            Err(ProviderError::Other(message))
                if message.contains("to/conflict/file/")
                    || message.contains("to/conflict/folder/") =>
            {
                return Err(ProviderError::AlreadyExists(to.to_string()))
            }
            other => other?,
        };

        info!("Renamed {} to {}", from, to);
        Ok(())
    }

    /// `files/move_v2` never overwrites (it offers only `autorename`), so a
    /// replace sets the item at `to` aside, moves `from` in, and then deletes
    /// the one set aside, which Dropbox keeps among its deleted files: see
    /// [`super::replace_by_setting_aside`].
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // In the user's form: every call the helper makes encodes it once,
        // and the encoding is not idempotent.
        let (from, to) = (self.absolute_user_path(from), self.absolute_user_path(to));
        super::replace_by_setting_aside(self, &from, &to).await
    }

    /// No: a replace sets the old item aside, so the name is empty for a
    /// moment. The callers that need atomicity (CLI `edit`, MCP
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
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        if full_path.is_empty() {
            self.list_folder_all("").await?;
            return Ok(RemoteEntry::directory("/".into(), "/".into()));
        }
        let body = serde_json::json!({
            "path": full_path
        });

        let meta: DropboxMetadata = self.rpc_call("files/get_metadata", &body).await?;
        Ok(self.to_remote_entry(&meta))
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

    /// Dropbox `content_hash` from the file metadata (one API call, no
    /// content download). Exposed under the dedicated `dropbox` key:
    /// it is a SHA-256-of-block-SHA-256 scheme, not a plain file
    /// digest, so it is never reported as md5/sha1/sha256.
    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut out = HashMap::new();
        if let Some(v) = entry.metadata.get("dropbox") {
            out.insert("dropbox".to_string(), v.clone());
        }
        Ok(out)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok("Dropbox API v2".to_string())
    }

    fn supports_server_copy(&self) -> bool {
        true
    }

    fn supports_server_side_copy(&self) -> bool {
        true
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        // Legacy alias kept so CLI / MCP / provider_commands callers keep
        // working. The real `files/copy_v2` implementation lives on
        // `server_side_copy` (S3-T10 migration, v4.0.0).
        StorageProvider::server_side_copy(self, from, to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_path = if from.starts_with('/') {
            self.normalize_path(from)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, from))
        };

        let to_path = if to.starts_with('/') {
            self.normalize_path(to)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, to))
        };

        let body = serde_json::json!({
            "from_path": from_path,
            "to_path": to_path
        });

        let _: serde_json::Value = self.rpc_call("files/copy_v2", &body).await?;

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
        let url = format!("{}/users/get_space_usage", API_BASE);

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ProviderError::Other(format!(
                "Space usage failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        struct Allocation {
            allocated: u64,
        }
        #[derive(Deserialize)]
        struct SpaceUsage {
            used: u64,
            allocation: Allocation,
        }

        let usage: SpaceUsage = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        Ok(StorageInfo {
            used: usage.used,
            total: usage.allocation.allocated,
            free: usage.allocation.allocated.saturating_sub(usage.used),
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
        let full_path = self.share_path(path);
        refuse_root_share(&full_path)?;

        // Dropbox API: access "viewer"/"editor", password (Pro+ only), expires (Pro+ only)
        let access = match options.permissions.as_deref() {
            Some("edit") => "editor",
            _ => "viewer",
        };
        let password = options.password.clone().filter(|pw| !pw.is_empty());
        let sent: Vec<String> = password.iter().cloned().collect();
        // A whole second, as sent: the expiry Dropbox keeps is compared with
        // exactly this.
        // A duration no date holds is an error before anything is sent:
        // read as "no expiry", it made a permanent link.
        let deadline = match options.expires_in_secs {
            Some(secs) => Some(super::share_link_deadline(chrono::Utc::now(), secs)?),
            None => None,
        };
        // What was asked for, sent both to a new link and, when the file
        // already has one, to that link: a request never comes back with
        // less than it asked. The password is set by `require_password`
        // alone: the older `requested_visibility: password` also opens a
        // team-only link to anyone who holds the password.
        let mut asked = serde_json::json!({ "access": access });
        if let Some(deadline) = deadline {
            asked["expires"] =
                serde_json::Value::String(deadline.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        }
        if let Some(ref pw) = password {
            asked["link_password"] = serde_json::json!(pw);
            asked["require_password"] = serde_json::json!(true);
        }
        let mut settings = asked.clone();
        settings["allow_download"] = serde_json::json!(true);
        settings["audience"] = serde_json::json!("public");
        if password.is_none() {
            settings["requested_visibility"] = serde_json::json!("public");
        }
        let body = serde_json::json!({
            "path": full_path,
            "settings": settings
        });

        // Dropbox API: sharing/create_shared_link_with_settings
        let url = format!(
            "{}/sharing/create_shared_link_with_settings",
            self.rpc_api_base()
        );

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
        let text = response.text().await.unwrap_or_default();

        // The file already has a link: that link gets the settings asked
        // for. Returning it as it was handed out a link without the
        // password, the expiry or the access level the user had just chosen
        // (deep-scan item 52).
        // Only Dropbox's own tag says the file already has a link: the
        // phrase elsewhere in another 409 is not that answer.
        let conflict = (status == 409)
            .then(|| serde_json::from_str::<serde_json::Value>(&text).ok())
            .flatten()
            .filter(|reply| {
                reply
                    .pointer("/error/.tag")
                    .and_then(serde_json::Value::as_str)
                    == Some("shared_link_already_exists")
            });
        if let Some(conflict) = conflict {
            let existing = self.conflicting_link(&full_path, &conflict, access).await?;
            // A plain link asked for: the existing one is it. Changing
            // settings Dropbox does not offer the account (Basic has none)
            // would refuse a link that exists.
            if password.is_none() && deadline.is_none() {
                info!("Retrieved the existing share link of {}", path);
                return Ok(ShareLinkResult {
                    url: existing.url,
                    password: None,
                    expires_at: existing.expires,
                });
            }
            // Dropbox shows whether a link requires a password, never which
            // one: a new password on a link that already had one would look
            // the same applied or not. Set on a link stated to have none, the
            // password it then requires is the one sent.
            if password.is_some() && existing.password_protected() != Some(false) {
                return Err(ProviderError::Other(
                    "The file's existing shared link has a password already, or Dropbox does not say whether it has one, and Dropbox does not show a link's password, so a new one on it could not be confirmed; revoke the link in Dropbox and create it again with the password".to_string(),
                ));
            }
            let mut asked = asked;
            if let Some(settings) = asked.as_object_mut() {
                settings.remove("access");
            }
            let body = serde_json::json!({ "url": existing.url, "settings": asked });
            let url = format!(
                "{}/sharing/modify_shared_link_settings",
                self.rpc_api_base()
            );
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
            let text = response.text().await.unwrap_or_default();
            if !status.is_success() {
                let mut secret = sent.clone();
                secret.push(existing.url.clone());
                return Err(ProviderError::Other(format!(
                    "The file's existing shared link could not take the settings asked for: {} - {}",
                    status,
                    dropbox_reply_shown(&text, &secret)
                )));
            }
            let link: DropboxSharedLink = serde_json::from_str(&text).map_err(|e| {
                ProviderError::Other(format!(
                    "Dropbox accepted the new settings of the file's existing shared link but its answer could not be read ({}), so the link may have changed; check it in Dropbox before trying again",
                    super::json_parse_error(&e)
                ))
            })?;
            // The link existed before this request, so it is not revoked; the
            // change went through, so the link may differ from before.
            let link = self
                .confirmed_link(link, &full_path, access, password.is_some(), deadline)
                .await
                .map_err(|missing| {
                    ProviderError::Other(format!(
                        "Dropbox changed the settings of the file's existing shared link but does not confirm {missing}; check the link in Dropbox"
                    ))
                })?;
            info!(
                "Applied the requested settings to the share link of {}",
                path
            );
            return Ok(ShareLinkResult {
                url: link.url,
                password: None,
                expires_at: link.expires,
            });
        }

        if !status.is_success() {
            if text.contains("missing_scope") {
                return Err(ProviderError::AuthenticationFailed(
                    "Dropbox token missing 'sharing.write' scope. Please disconnect and reconnect Dropbox to refresh permissions.".to_string()
                ));
            }
            return Err(ProviderError::Other(format!(
                "Failed to create share link: {} - {}",
                status,
                dropbox_reply_shown(&text, &sent)
            )));
        }

        // Dropbox answered yes: a link may exist even when its answer cannot
        // be read, and nothing here can name it to revoke.
        let result: DropboxSharedLink = serde_json::from_str(&text).map_err(|e| {
            ProviderError::Other(format!(
                "Dropbox accepted the link request but its answer could not be read ({}), so a link may have been made; check the file's links in Dropbox before trying again",
                super::json_parse_error(&e)
            ))
        })?;

        // A new link Dropbox does not confirm with the access asked for,
        // password protection on when a password was sent, and the expiry
        // asked for is not handed out. Dropbox shows no password, only that
        // one is required; on a new link the only one set is the one sent.
        let url = result.url.clone();
        let result = match self
            .confirmed_link(result, &full_path, access, password.is_some(), deadline)
            .await
        {
            Ok(result) => result,
            Err(missing) => {
                let removed = match self.revoke_shared_link(&url).await {
                    Ok(()) => "it was revoked again",
                    Err(_) => "revoking it failed too, so revoke it in Dropbox",
                };
                return Err(ProviderError::Other(format!(
                    "Dropbox created the shared link without {missing}; {removed}"
                )));
            }
        };
        info!("Created a share link for {}", path);
        Ok(ShareLinkResult {
            url: result.url,
            password: None,
            expires_at: result.expires,
        })
    }

    async fn list_share_links(&mut self, path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        let full_path = self.share_path(path);
        let links = self
            .direct_shared_links(&full_path)
            .await?
            .into_iter()
            .map(|link| {
                let visibility = link
                    .link_permissions
                    .as_ref()
                    .and_then(|lp| lp.get("resolved_visibility"))
                    .and_then(|v| v.get(".tag"))
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string());
                // The link's URL is its identity: Dropbox's `id` names the
                // file, which every link of it shares.
                ShareLinkInfo {
                    id: link.url.clone(),
                    password_protected: link.password_protected() == Some(true),
                    url: link.url,
                    created_at: None,
                    expires_at: link.expires,
                    permissions: visibility,
                }
            })
            .collect();

        Ok(links)
    }

    async fn remove_share_link(&mut self, path: &str) -> Result<(), ProviderError> {
        // Unsharing the file drops every link of it: a view link and an
        // edit link can stand side by side, and revoking the first listed
        // left the other open.
        let full_path = self.share_path(path);
        let links = self.direct_shared_links(&full_path).await?;
        if links.is_empty() {
            return Err(ProviderError::Other(
                "No share link found to remove".to_string(),
            ));
        }
        let total = links.len();
        let mut failed = 0;
        let mut first_error = None;
        for link in &links {
            if let Err(error) = self.revoke_shared_link(&link.url).await {
                failed += 1;
                first_error.get_or_insert(error);
            }
        }
        if let Some(error) = first_error {
            return Err(ProviderError::Other(format!(
                "{failed} of the file's {total} shared links could not be revoked: {error}"
            )));
        }
        info!("Revoked {} share link(s) for {}", total, path);
        Ok(())
    }

    async fn remove_share_link_by_id(
        &mut self,
        path: &str,
        link_id: &str,
    ) -> Result<(), ProviderError> {
        // The id `list_share_links` handed out is the link's URL, and the
        // link revoked is that one, not the first the path lists. The URL
        // opens the file, so it is named in no error and no log.
        let full_path = self.share_path(path);
        let link = self
            .direct_shared_links(&full_path)
            .await?
            .into_iter()
            .find(|link| link.url == link_id)
            .ok_or_else(|| {
                ProviderError::NotFound(
                    "The share link to revoke is no longer listed for this file".to_string(),
                )
            })?;
        self.revoke_shared_link(&link.url).await?;
        info!("Revoked a share link for {}", path);
        Ok(())
    }

    fn supports_versions(&self) -> bool {
        true
    }

    async fn list_versions(
        &mut self,
        path: &str,
    ) -> Result<Vec<super::FileVersion>, ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        // The current revision is the file's own `rev`. A deleted file keeps
        // revisions it can be restored from: its metadata is asked with
        // include_deleted (without it the call answers not_found), and row 0
        // is then the deletion, so no earlier revision reads as current.
        let by_path = serde_json::json!({ "path": full_path, "include_deleted": true });
        let mut meta: DropboxMetadata = self.version_metadata(&by_path).await?;
        // A live file's history is asked by its id (mode `id`): by path,
        // Dropbox answers the revisions of every file that had the path, so
        // a path deleted and made again reads as several files. A deleted
        // file has no live id, and its history is asked by path.
        let live_id = if meta.tag == "deleted" {
            None
        } else {
            meta.id.clone()
        };
        let request = match &live_id {
            Some(id) => serde_json::json!({ "path": id, "mode": "id", "limit": 100 }),
            None => serde_json::json!({ "path": full_path, "limit": 100 }),
        };

        let mut budget = super::VersionListingBudget::default();
        let body = self.list_revisions_page(&request).await?;
        budget.count(body.len(), &full_path)?;
        // A deleted file's history is read by path, which Dropbox pages
        // with `before_rev` while it answers `has_more`: every page is read
        // (within the shared limits), so no revision is left out of the
        // dialog. A live file's is read by id, whose mode has no paging.
        let body = if live_id.is_none() {
            self.revisions_before(&full_path, body, &mut budget).await?
        } else {
            body
        };
        #[derive(Deserialize)]
        struct ListedRevision {
            id: Option<String>,
        }
        #[derive(Deserialize)]
        struct Listed {
            #[serde(default)]
            entries: Vec<ListedRevision>,
            server_deleted: Option<String>,
        }
        let listed: Listed = serde_json::from_str(&body).map_err(|e| {
            ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
        })?;
        let replaced = || {
            ProviderError::NotFound(format!(
                "{full_path} was replaced while its versions were read: list its versions again"
            ))
        };
        if meta.tag == "deleted" {
            // A deleted file's history is read by path: a file put there
            // while it was read would be overwritten by a restore of it.
            let after: DropboxMetadata = self.version_metadata(&by_path).await?;
            if after.tag != "deleted" {
                return Err(replaced());
            }
        }
        if let Some(file_id) = &live_id {
            // The history and the path must still describe one file: the
            // path is read again after the history, and a file put there in
            // between (another id) is refused, as is a history entry of
            // another file.
            if listed
                .entries
                .iter()
                .any(|r| r.id.as_ref().is_some_and(|id| id != file_id))
            {
                return Err(replaced());
            }
            let after: DropboxMetadata = self.version_metadata(&by_path).await?;
            if after.tag == "deleted" || after.id.as_ref() != Some(file_id) {
                return Err(replaced());
            }
            meta = after;
        }
        let current = if meta.tag == "deleted" {
            Some(super::FileVersion {
                id: super::CURRENT_VERSION_ID.to_string(),
                // When Dropbox knows it, the time of the deletion.
                modified: listed.server_deleted,
                size: 0,
                modified_by: None,
                deleted: true,
            })
        } else {
            meta.rev.clone().map(|rev| super::FileVersion {
                id: rev,
                modified: meta.server_modified.clone(),
                size: meta.size,
                modified_by: None,
                deleted: false,
            })
        };
        revisions_in_dialog_order(&body, current)
    }

    /// A revision id names one revision of one file, whatever the path holds
    /// now: the download is of the file it was listed from.
    async fn download_version(
        &mut self,
        _path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        refuse_the_deletion_row(version_id)?;
        let arg = serde_json::json!({
            "path": format!("rev:{}", version_id)
        });

        let url = format!("{}/files/download", self.content_api_base());

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header("Dropbox-API-Arg", arg.to_string())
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

        super::save_version_body(response, local_path, "Download version failed").await
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        refuse_the_deletion_row(version_id)?;
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };
        // files/list_revisions answers at most 100 revisions and has no
        // cursor: a revision it leaves out is read on its own before the
        // listing can refuse it. A listing that cannot be read sends no
        // restore, as for every provider.
        let mut versions = self
            .list_versions(path)
            .await
            .map_err(|e| super::restore_needs_its_listing(path, e))?;
        if !versions.iter().any(|v| super::listed_as(v, version_id)) {
            versions.extend(
                self.revision_outside_the_listing(&full_path, version_id)
                    .await?,
            );
        }
        let selected = super::restore_preflight(&versions, path, version_id)?;

        let body = serde_json::json!({
            "path": full_path,
            "rev": version_id
        });

        // Sent and not refused is applied as far as a retry goes: a second
        // files/restore would make another revision on top.
        let restored: serde_json::Value = self
            .rpc_call_classified("files/restore", &body)
            .await
            .map_err(|failed| {
                if failed.maybe_applied {
                    super::applied_unconfirmed(format!(
                        "the restore of revision {version_id} of {path} was sent, but its answer \
                         did not come or could not be read: list its versions again before \
                         restoring again"
                    ))
                } else {
                    failed.error
                }
            })?;
        info!("Restored {} to revision {}", path, version_id);
        // The answer is the file as restored, with the revision the restore
        // made, which must then be the one on top: a receipt that names none
        // cannot confirm which file is there now.
        let Some(made) = restored
            .get("rev")
            .and_then(|rev| rev.as_str())
            .filter(|rev| !rev.trim().is_empty())
            .map(str::to_string)
        else {
            return Err(super::applied_unconfirmed(format!(
                "Dropbox accepted the restore of revision {version_id} of {path}, but its answer \
                 names no revision, so the restore is not confirmed: list its versions again \
                 before restoring again"
            )));
        };
        let preflight = selected.made_current(Some(made));
        super::confirm_version_restored(self, path, Some(&preflight)).await
    }

    fn supports_thumbnails(&self) -> bool {
        true
    }

    async fn get_thumbnail(&mut self, path: &str) -> Result<String, ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        let arg = serde_json::json!({
            "path": full_path,
            "format": "jpeg",
            "size": "w256h256"
        });

        let url = format!("{}/files/get_thumbnail_v2", CONTENT_BASE);

        let response = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header().await?)
            .header("Dropbox-API-Arg", arg.to_string())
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

        // Return as base64 data URI
        Ok(format!(
            "data:image/jpeg;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)
        ))
    }

    fn supports_locking(&self) -> bool {
        true
    }

    async fn lock_file(&mut self, path: &str, _timeout: u64) -> Result<LockInfo, ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        let body = serde_json::json!({
            "entries": [{
                ".tag": "path_lookup",
                "path": full_path
            }]
        });

        let url = format!("{}/files/lock_file_batch", API_BASE);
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
                "Lock failed: {}",
                sanitize_api_error(&text)
            )));
        }

        #[derive(Deserialize)]
        struct LockContent {
            #[serde(default)]
            lock_holder_account_id: Option<String>,
        }
        #[derive(Deserialize)]
        struct LockEntry {
            #[serde(default)]
            lock: Option<LockContent>,
        }
        #[derive(Deserialize)]
        struct LockResult {
            #[serde(rename = ".tag")]
            tag: String,
            #[serde(flatten)]
            entry: Option<LockEntry>,
        }
        #[derive(Deserialize)]
        struct LockBatchResponse {
            entries: Vec<LockResult>,
        }

        let result: LockBatchResponse = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        if let Some(entry) = result.entries.first() {
            if entry.tag == "success" {
                let owner = entry
                    .entry
                    .as_ref()
                    .and_then(|e| e.lock.as_ref())
                    .and_then(|l| l.lock_holder_account_id.clone());
                return Ok(LockInfo {
                    token: full_path.clone(),
                    owner,
                    timeout: 0,
                    exclusive: true,
                });
            }
        }

        Err(ProviderError::Other(
            "Lock failed: no success entry".to_string(),
        ))
    }

    async fn unlock_file(&mut self, path: &str, _lock_token: &str) -> Result<(), ProviderError> {
        let full_path = if path.starts_with('/') {
            self.normalize_path(path)
        } else {
            self.normalize_path(&format!("{}/{}", self.current_path, path))
        };

        let body = serde_json::json!({
            "entries": [{
                ".tag": "path_lookup",
                "path": full_path
            }]
        });

        let url = format!("{}/files/unlock_file_batch", API_BASE);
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
                "Unlock failed: {}",
                sanitize_api_error(&text)
            )));
        }

        info!("Unlocked file: {}", path);
        Ok(())
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_multipart: true,
            multipart_threshold: DROPBOX_SESSION_THRESHOLD,
            multipart_part_size: DROPBOX_MULTIPART_PART_SIZE,
            // Concurrent upload sessions allow parallel `append_v2` calls at
            // distinct byte offsets. Aligned with the 4-slot budget the AIMD
            // controller defaults to so the chunk fan-out actually parallelises.
            multipart_max_parallel: DROPBOX_TRANSFER_MAX_SESSIONS as u8,
            supports_resume_download: true,
            supports_resume_upload: true,
            ..Default::default()
        }
    }

    // DAG-P1-05B: concurrent session part appends are addressable from the
    // opaque MultipartHandle + part number, so each part can run on an
    // independent clone that shares the OAuth refresh guard and its own
    // reqwest client. Begin / close-before-finish / finish / abort stay on
    // the primary; part workers never close or finish the session.
    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        ProviderTransferExecutorKind::HttpClonePool
    }

    fn transfer_executor_max_sessions(&self) -> u16 {
        DROPBOX_TRANSFER_MAX_SESSIONS
    }

    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        Ok(Box::new(self.clone()))
    }

    // Shaped-graph multipart trait wiring (S2-T02).
    //
    // Dropbox's "concurrent" upload session (per the v2 HTTP API) is the
    // natural fit for the trait's `upload_part` semantics:
    //   1. `upload_session/start` with body=empty + `session_type=concurrent`
    //      and `close: false` returns a durable `session_id`. The trait
    //      handle stores it together with `total_size` / `part_size` so
    //      `upload_part` can derive the per-call byte offset.
    //   2. `upload_session/append_v2` accepts parts in any order as long
    //      as `cursor.offset` aligns with the actual byte position.
    //   3. `upload_session/finish` with body=empty + `cursor.offset =
    //      total_size` + a `commit` block finalises the file at the
    //      destination path.
    //   4. Dropbox has no explicit abort. Sessions GC after 48h, so the
    //      abort method is a no-op (best-effort `Ok(())`).
    //
    // Concurrent mode requires the start + finish calls to have empty
    // bodies, which is why every chunk goes through `append_v2` instead
    // of being attached to the boundary calls.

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
                "Dropbox multipart upload requires non-zero total_size".to_string(),
            ));
        }

        let normalised = self.normalize_path(remote_path);
        let start_url = format!("{}/files/upload_session/start", self.content_api_base());
        let start_arg = serde_json::json!({
            "session_type": { ".tag": "concurrent" },
            "close": false
        });

        let auth = self.auth_header().await?;
        let response = self
            .client
            .post(&start_url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("Dropbox-API-Arg", start_arg.to_string())
            // Concurrent session start MUST have an empty body per the
            // Dropbox API contract.
            .body(Vec::<u8>::new())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_header = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let text = response.text().await.unwrap_or_default();
            let mut msg = format!(
                "Dropbox upload_session/start failed (HTTP {}): {}",
                status,
                session_error_text(&text)
            );
            if let Some(tail) =
                dropbox_retry_marker_tail(status.as_u16(), &text, retry_header.as_deref())
            {
                msg.push_str(&tail);
            }
            return Err(ProviderError::Other(msg));
        }

        #[derive(Deserialize)]
        struct SessionStart {
            session_id: String,
        }
        let session: SessionStart = response
            .json()
            .await
            .map_http_err(|e| ProviderError::Other(format!("Parse error: {}", e)))?;

        let meta = DropboxMultipartMeta {
            session_id: session.session_id,
            total: total_size,
            part: dropbox_runner_part_size(total_size),
            path: normalised,
            client_modified: local_source_path.and_then(super::local_modified_rfc3339),
        };
        Ok(MultipartHandle {
            upload_id: meta.encode(),
            remote_path: remote_path.to_string(),
        })
    }

    // DAG-P2-05: Dropbox append_v2 is a single send with a known length and no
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
                "Dropbox upload_part requires 1-based part_number".to_string(),
            ));
        }
        let part_len = body.len();
        if part_len == 0 {
            return Err(ProviderError::Other(
                "Dropbox upload_part received empty data".to_string(),
            ));
        }
        let meta = DropboxMultipartMeta::decode(&handle.upload_id)?;
        let offset = (part_number as u64 - 1) * meta.part;
        let end = offset
            .checked_add(part_len)
            .ok_or_else(|| ProviderError::Other("Dropbox part offset overflow".to_string()))?;
        if end > meta.total {
            return Err(ProviderError::Other(format!(
                "Dropbox part {} exceeds declared total: offset {} + len {} > total {}",
                part_number, offset, part_len, meta.total
            )));
        }

        let append_url = format!("{}/files/upload_session/append_v2", self.content_api_base());
        let append_arg = serde_json::json!({
            "cursor": {
                "session_id": meta.session_id,
                "offset": offset
            },
            "close": false
        });

        let auth = self.auth_header().await?;
        let response = self
            .client
            .post(&append_url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("Dropbox-API-Arg", append_arg.to_string())
            // DAG-P2-05: explicit length so the streamed body is fixed-length,
            // never chunked.
            .header("Content-Length", part_len.to_string())
            .body(body.into_reqwest_body())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_header = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let text = response.text().await.unwrap_or_default();
            let mut msg = format!(
                "Dropbox upload_part {} failed (HTTP {}): {}",
                part_number,
                status,
                session_error_text(&text)
            );
            if let Some(tail) =
                dropbox_retry_marker_tail(status.as_u16(), &text, retry_header.as_deref())
            {
                msg.push_str(&tail);
            }
            return Err(ProviderError::Other(msg));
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
        let meta = DropboxMultipartMeta::decode(&handle.upload_id)?;
        let expected = meta.total.div_ceil(meta.part).max(1) as usize;
        if parts.len() != expected {
            return Err(ProviderError::TransferFailed(format!(
                "Dropbox complete: expected {} parts, runner committed {}",
                expected,
                parts.len()
            )));
        }

        // Concurrent upload sessions MUST be closed explicitly before
        // `finish` is invoked. The protocol path: send a no-op
        // `append_v2` with `close: true` and an empty body at the
        // closing offset; then call `finish`. Without this Dropbox
        // returns 409 `concurrent_session_not_closed/`.
        let close_url = format!("{}/files/upload_session/append_v2", self.content_api_base());
        let close_arg = serde_json::json!({
            "cursor": {
                "session_id": meta.session_id,
                "offset": meta.total
            },
            "close": true
        });
        let auth_close = self.auth_header().await?;
        let close_response = self
            .client
            .post(&close_url)
            .header(AUTHORIZATION, auth_close)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("Dropbox-API-Arg", close_arg.to_string())
            .body(Vec::<u8>::new())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        if !close_response.status().is_success() {
            let status = close_response.status();
            let retry_header = close_response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let text = close_response.text().await.unwrap_or_default();
            let mut msg = format!(
                "Dropbox upload_session/append_v2 close=true failed (HTTP {}): {}",
                status,
                session_error_text(&text)
            );
            if let Some(tail) =
                dropbox_retry_marker_tail(status.as_u16(), &text, retry_header.as_deref())
            {
                msg.push_str(&tail);
            }
            return Err(ProviderError::Other(msg));
        }

        let finish_url = format!("{}/files/upload_session/finish", self.content_api_base());
        let finish_arg = serde_json::json!({
            "cursor": {
                "session_id": meta.session_id,
                "offset": meta.total
            },
            "commit": commit_arg(&meta.path, meta.client_modified.as_deref())
        });

        let auth = self.auth_header().await?;
        let response = self
            .client
            .post(&finish_url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("Dropbox-API-Arg", finish_arg.to_string())
            .body(Vec::<u8>::new())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_header = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            let text = response.text().await.unwrap_or_default();
            let mut msg = format!(
                "Dropbox upload_session/finish failed (HTTP {}): {}",
                status,
                session_error_text(&text)
            );
            if let Some(tail) =
                dropbox_retry_marker_tail(status.as_u16(), &text, retry_header.as_deref())
            {
                msg.push_str(&tail);
            }
            return Err(ProviderError::Other(msg));
        }
        Ok(())
    }

    async fn abort_multipart_upload(
        &mut self,
        _handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        // Dropbox has no explicit abort endpoint. Concurrent upload
        // sessions GC after 48h on the server side. Treat the call as a
        // best-effort no-op so the runner's failure-path abort cannot
        // mask the original transfer error.
        Ok(())
    }
}

/// A `files/list_revisions` answer in the order every `list_versions`
/// answers in ([`super::versions_current_first`]). Dropbox lists the current
/// revision too and leaves the order unspecified; `current`, the file's own
/// metadata, names the current one, and is row 0 itself when the list does
/// not hold that revision yet.
/// The row a deleted file lists on top (`current`) is its deletion, not a
/// revision: Dropbox has no content for it, so no `rev:current` is asked.
fn refuse_the_deletion_row(version_id: &str) -> Result<(), ProviderError> {
    if version_id == super::CURRENT_VERSION_ID {
        return Err(ProviderError::NotSupported(
            "This row is the deletion of the file: it has no contents. Use a version below it."
                .into(),
        ));
    }
    Ok(())
}

fn revisions_in_dialog_order(
    body: &str,
    current: Option<super::FileVersion>,
) -> Result<Vec<super::FileVersion>, ProviderError> {
    let current_rev = current.as_ref().map(|v| v.id.clone());
    #[derive(Deserialize)]
    struct RevisionEntry {
        rev: String,
        size: u64,
        server_modified: String,
    }
    #[derive(Deserialize)]
    struct RevisionList {
        entries: Vec<RevisionEntry>,
    }
    let list: RevisionList = serde_json::from_str(body).map_err(|e| {
        ProviderError::Other(format!("Parse error: {}", super::json_parse_error(&e)))
    })?;
    super::versions_current_first(
        list.entries
            .into_iter()
            .map(|r| super::FileVersion {
                id: r.rev,
                modified: Some(r.server_modified),
                size: r.size,
                modified_by: None,
                deleted: false,
            })
            .collect(),
        |v| Some(&v.id) == current_rev.as_ref(),
        // A revision uploaded between the two calls is the file's rev but
        // not in the list yet: it is row 0 from the metadata, so no listed
        // revision is labelled Current.
        || current,
        |v| super::version_time_millis(v.modified.as_deref()),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_session_keeps_its_id_out_of_the_message() {
        let body = r#"{"error_summary":"path/disallowed_name/.","error":{".tag":"path"},"upload_session_id":"AAAAsecret"}"#;
        assert_eq!(session_error_text(body), "path/disallowed_name/.");
        assert_eq!(session_error_text("gateway down"), "gateway down");
        let no_summary = session_error_text(r#"{"error":"x","upload_session_id":"AAAAsecret"}"#);
        assert!(!no_summary.contains("AAAAsecret"), "{no_summary}");
        let plain_id = session_error_text(r#"{"error":"x","session_id":"AAAAsecret"}"#);
        assert!(!plain_id.contains("AAAAsecret"), "{plain_id}");
    }

    #[test]
    fn a_commit_carries_the_file_date_when_it_is_known() {
        let commit = commit_arg("/a.txt", Some("2021-03-04T05:06:07Z"));
        assert_eq!(commit["client_modified"], "2021-03-04T05:06:07Z");
        assert_eq!(commit["mode"], "overwrite");
        assert!(commit_arg("/a.txt", None).get("client_modified").is_none());
    }

    /// `delete_permanent` against a local stand-in for `files/permanently_delete`.
    async fn permanent_delete_answer(
        status: u16,
        body: &'static str,
    ) -> Result<bool, ProviderError> {
        use axum::response::IntoResponse;
        // Only `files/permanently_delete` answers, and only for the folder
        // asked for: a call to `files/delete_v2` (a soft delete) gets 404 and
        // another target a 409, so neither can pass for the answer below.
        let app = axum::Router::new().route(
            "/files/permanently_delete",
            axum::routing::post(move |request: axum::Json<serde_json::Value>| async move {
                if request.0["path"] != "/aeroftp-bench" {
                    return (axum::http::StatusCode::CONFLICT, "wrong target").into_response();
                }
                (axum::http::StatusCode::from_u16(status).unwrap(), body).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let outcome = provider.delete_permanent("/aeroftp-bench").await;
        server.abort();
        outcome
    }

    /// #368: the plain-text refusal of the app's permission is a reason the
    /// trash keeps the item (a benchmark prints it as a note), still an error
    /// for any explicit delete; the token's `missing_scope` keeps its
    /// reconnect hint, and any other 400 stays the error it was.
    #[tokio::test]
    async fn permanent_delete_refused_by_the_app_permission_is_not_supported() {
        let refused = permanent_delete_answer(
            400,
            "Error in call to API function \"files/permanently_delete\": Your app (ID: 1234567) is not permitted to access this endpoint because it does not have the required scope 'files.permanent_delete'. The owner of the app can enable the scope for the app using the Permissions tab on the App Console.",
        )
        .await;
        match refused {
            Err(ProviderError::NotSupported(why)) => {
                assert!(why.contains("Permissions tab"), "{why}");
                assert!(!why.contains("1234567"), "{why}");
                assert!(!why.to_lowercase().contains("empty"), "{why}");
            }
            other => panic!("expected NotSupported, got {other:?}"),
        }
        let token = permanent_delete_answer(
            400,
            r#"{"error_summary":"missing_scope/","error":{".tag":"missing_scope","required_scope":"files.permanent_delete"}}"#,
        )
        .await;
        assert!(
            matches!(&token, Err(ProviderError::Other(m)) if m.contains("reconnect")),
            "{token:?}"
        );
        let other = permanent_delete_answer(400, "Error in call to API function: bad path").await;
        assert!(
            matches!(&other, Err(ProviderError::Other(m)) if m.contains("Permanent delete failed 400")),
            "{other:?}"
        );
        assert!(matches!(permanent_delete_answer(200, "{}").await, Ok(true)));
    }

    #[tokio::test]
    async fn probe_contract_dropbox_root_uses_a_supported_probe() {
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::post(|uri: axum::http::Uri| async move {
                if uri.path().ends_with("/list_folder") {
                    axum::Json(serde_json::json!({"entries":[],"cursor":"done","has_more":false}))
                        .into_response()
                } else {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        "root metadata path is invalid",
                    )
                        .into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        assert!(provider.list("/").await.unwrap().is_empty());
        let outcome = provider.stat("/").await;
        server.abort();
        assert!(
            matches!(outcome, Ok(ref root) if root.is_dir),
            "{outcome:?}"
        );
    }
    use super::*;

    #[test]
    fn trash_revision_selects_recoverable_revision_and_deletion_date() {
        let body = r#"{"is_deleted":true,"server_deleted":"2026-09-06T00:00:00Z","entries":[{"rev":"expired","is_restorable":false},{"rev":"recoverable","size":42,"is_restorable":true}]}"#;
        let TrashRevision::File {
            rev,
            size,
            deleted_at,
        } = parse_trash_revision(reqwest::StatusCode::OK, body).unwrap()
        else {
            panic!("expected file")
        };
        assert_eq!(rev, "recoverable");
        assert_eq!(size, 42);
        assert_eq!(deleted_at.as_deref(), Some("2026-09-06T00:00:00Z"));
    }

    #[test]
    fn trash_revision_does_not_guess_folders_from_missing_or_expired_files() {
        for body in [
            r#"{"error":{".tag":"path","path":{".tag":"not_found"}}}"#,
            r#"{"error":{".tag":"path","path":{".tag":"restricted_content"}}}"#,
        ] {
            assert!(parse_trash_revision(reqwest::StatusCode::CONFLICT, body).is_err());
        }
        assert!(matches!(
            parse_trash_revision(
                reqwest::StatusCode::CONFLICT,
                r#"{"error":{".tag":"path","path":{".tag":"not_file"}}}"#
            )
            .unwrap(),
            TrashRevision::Folder
        ));
        for body in [
            r#"{"is_deleted":false,"entries":[{"rev":"live"}]}"#,
            r#"{"is_deleted":true,"entries":[{"rev":"expired","is_restorable":false}]}"#,
            r#"{"is_deleted":true,"entries":[]}"#,
        ] {
            assert!(parse_trash_revision(reqwest::StatusCode::OK, body).is_err());
        }
    }

    fn test_provider() -> DropboxProvider {
        DropboxProvider::new(DropboxConfig::new("app-key", "app-secret"))
    }

    fn current_account(account_id: &str, root_namespace_id: &str) -> serde_json::Value {
        serde_json::json!({
            "account_id": account_id,
            "email": "shared@example.test",
            "root_info": {
                ".tag": "user",
                "root_namespace_id": root_namespace_id,
            }
        })
    }

    fn connect_account_for_test(provider: &mut DropboxProvider, body: serde_json::Value) {
        provider.apply_current_account_response(&body);
        provider.connected = true;
    }

    #[test]
    fn dropbox_identity_is_stable_across_reconnects_and_excludes_email() {
        let mut provider = test_provider();
        assert!(provider.sync_namespace_identity().is_none());

        connect_account_for_test(&mut provider, current_account("dbid:account-a", "root-a"));
        let expected = serde_json::json!(["dbid:account-a", "root-a"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(expected.as_str())
        );
        assert!(!provider
            .sync_namespace_identity()
            .unwrap()
            .contains("shared@example.test"));
        assert_eq!(provider.endpoint_identity().account, expected);
        assert_eq!(
            provider.clone().sync_namespace_identity().as_deref(),
            Some(expected.as_str())
        );

        let mut reconnected = current_account("dbid:account-a", "root-a");
        reconnected["email"] = serde_json::json!("renamed@example.test");
        connect_account_for_test(&mut provider, reconnected);
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(expected.as_str())
        );
    }

    #[tokio::test]
    async fn dropbox_unauthenticated_reconnect_clears_identity() {
        let mut provider = test_provider().with_profile_id("missing-dropbox-stable-identity");
        connect_account_for_test(&mut provider, current_account("dbid:account-a", "root-a"));
        assert!(!provider.is_authenticated());

        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.account_id.is_none());
        assert!(provider.root_namespace_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.resume_account().is_none());
    }

    #[test]
    fn dropbox_identity_separates_accounts_and_roots_sharing_an_email() {
        let mut provider = test_provider();
        connect_account_for_test(&mut provider, current_account("dbid:account-a", "root-a"));
        let first = provider.sync_namespace_identity().unwrap();

        connect_account_for_test(&mut provider, current_account("dbid:account-b", "root-a"));
        let other_account = provider.sync_namespace_identity().unwrap();
        assert_ne!(other_account, first);
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );

        let mut team_root = current_account("dbid:account-b", "root-b");
        team_root["root_info"][".tag"] = serde_json::json!("team");
        connect_account_for_test(&mut provider, team_root);
        assert_ne!(provider.sync_namespace_identity().unwrap(), other_account);
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );
    }

    #[test]
    fn dropbox_identity_defines_missing_or_malformed_root_namespace() {
        let bodies = [
            serde_json::json!({
                "account_id": "dbid:account-a",
                "email": "shared@example.test"
            }),
            serde_json::json!({
                "account_id": "dbid:account-a",
                "email": "shared@example.test",
                "root_info": null
            }),
            serde_json::json!({
                "account_id": "dbid:account-a",
                "email": "shared@example.test",
                "root_info": {"root_namespace_id": 42}
            }),
        ];
        let expected = serde_json::json!(["dbid:account-a", null]).to_string();

        for body in bodies {
            let mut provider = test_provider();
            connect_account_for_test(&mut provider, body.clone());
            assert_eq!(
                provider.sync_namespace_identity().as_deref(),
                Some(expected.as_str())
            );
            connect_account_for_test(&mut provider, body);
            assert_eq!(
                provider.sync_namespace_identity().as_deref(),
                Some(expected.as_str())
            );

            connect_account_for_test(&mut provider, current_account("dbid:account-a", "root-a"));
            assert_ne!(provider.sync_namespace_identity().unwrap(), expected);
        }
    }

    #[test]
    fn dropbox_endpoint_identity_preserves_account_id_case() {
        let mut provider = test_provider();
        connect_account_for_test(&mut provider, current_account("dbid:Account-A", "root-a"));
        let uppercase = provider.endpoint_identity().account;

        connect_account_for_test(&mut provider, current_account("dbid:account-a", "root-a"));
        let lowercase = provider.endpoint_identity().account;
        assert_ne!(uppercase, lowercase);
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );
    }

    #[test]
    fn dropbox_resume_account_prefers_stable_identity_and_falls_back_to_email() {
        let mut provider = test_provider();
        provider.account_email = Some("fallback@example.test".to_string());
        assert_eq!(
            provider.resume_account().as_deref(),
            Some("fallback@example.test")
        );

        connect_account_for_test(&mut provider, current_account("dbid:account-a", "root-a"));
        let stable = serde_json::json!(["dbid:account-a", "root-a"]).to_string();
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));
        provider.account_email = Some("renamed@example.test".to_string());
        assert_eq!(provider.resume_account().as_deref(), Some(stable.as_str()));

        provider.apply_current_account_response(&serde_json::json!({
            "email": "fallback@example.test",
            "account_id": " ",
            "root_info": {"root_namespace_id": "root-a"}
        }));
        assert!(provider.sync_namespace_identity().is_none());
        assert_eq!(
            provider.resume_account().as_deref(),
            Some("fallback@example.test")
        );

        provider.apply_current_account_response(&serde_json::json!({"account_id": " "}));
        assert_eq!(
            provider.account_email().as_deref(),
            Some("fallback@example.test")
        );
    }

    #[tokio::test]
    async fn dropbox_disconnect_clears_stable_account_identity() {
        let mut provider = test_provider();
        connect_account_for_test(&mut provider, current_account("dbid:account-a", "root-a"));
        provider.disconnect().await.unwrap();
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.account_id.is_none());
        assert!(provider.root_namespace_id.is_none());
    }

    #[test]
    fn normalize_path_returns_empty_for_root_and_slash_prefix_for_rest() {
        let p = test_provider();
        assert_eq!(p.normalize_path(""), "");
        assert_eq!(p.normalize_path("/"), "");
        assert_eq!(p.normalize_path("///"), "");
        assert_eq!(p.normalize_path("foo"), "/foo");
        assert_eq!(p.normalize_path("/foo"), "/foo");
        assert_eq!(p.normalize_path("/foo/"), "/foo");
        assert_eq!(p.normalize_path("foo/bar"), "/foo/bar");
    }

    #[test]
    fn normalize_path_trims_multiple_slashes_at_both_ends() {
        let p = test_provider();
        assert_eq!(p.normalize_path("///foo///"), "/foo");
    }

    #[test]
    fn oauth_config_uses_provider_configured_keys() {
        let p = test_provider();
        let oauth = p.oauth_config();
        // keys have been threaded through to OAuthConfig
        assert_eq!(oauth.client_id, "app-key");
    }

    fn make_provider_config() -> ProviderConfig {
        ProviderConfig {
            name: "test-dropbox".to_string(),
            provider_type: ProviderType::Dropbox,
            host: String::new(),
            port: None,
            username: None,
            password: None,
            initial_path: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn dropbox_config_from_provider_config_prefers_app_key_over_client_id() {
        let mut cfg = make_provider_config();
        cfg.extra
            .insert("app_key".to_string(), "primary".to_string());
        cfg.extra
            .insert("client_id".to_string(), "fallback".to_string());
        cfg.extra
            .insert("app_secret".to_string(), "secret".to_string());
        let out = DropboxConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(out.app_key, "primary");
        assert_eq!(out.app_secret, "secret");
    }

    #[test]
    fn dropbox_config_from_provider_config_falls_back_to_client_id() {
        let mut cfg = make_provider_config();
        cfg.extra
            .insert("client_id".to_string(), "fallback".to_string());
        cfg.extra
            .insert("client_secret".to_string(), "s".to_string());
        let out = DropboxConfig::from_provider_config(&cfg).unwrap();
        assert_eq!(out.app_key, "fallback");
        assert_eq!(out.app_secret, "s");
    }

    // T-DEBT-05 S1-T02c: Dropbox rate-limit detection + marker emission.

    #[test]
    fn dropbox_is_rate_limited_recognises_429() {
        assert!(dropbox_is_rate_limited(429, ""));
        assert!(dropbox_is_rate_limited(429, "anything"));
    }

    #[test]
    fn dropbox_is_rate_limited_recognises_409_with_too_many_requests_tag() {
        let body = r#"{"error":{".tag":"too_many_requests"},"retry_after":30}"#;
        assert!(dropbox_is_rate_limited(409, body));
        let body_w = r#"{"error":{".tag":"too_many_write_operations"},"retry_after":15}"#;
        assert!(dropbox_is_rate_limited(409, body_w));
    }

    #[test]
    fn dropbox_is_rate_limited_rejects_non_throttle() {
        assert!(!dropbox_is_rate_limited(500, ""));
        assert!(!dropbox_is_rate_limited(
            409,
            r#"{"error":{".tag":"path/conflict"}}"#
        ));
        assert!(!dropbox_is_rate_limited(200, "any"));
    }

    #[test]
    fn permanent_delete_scope_refusal_is_recognised_from_the_plain_text_400() {
        // The body Dropbox sent in #368, with a synthetic app id.
        let body = "Error in call to API function \"files/permanently_delete\": Your app (ID: 1234567) is not permitted to access this endpoint because it does not have the required scope 'files.permanent_delete'. The owner of the app can enable the scope for the app using the Permissions tab on the App Console.";
        assert!(permanent_delete_scope_refused(400, body));
        // Another status, or another endpoint's scope, stays a real error.
        assert!(!permanent_delete_scope_refused(401, body));
        assert!(!permanent_delete_scope_refused(
            400,
            "Your app is not permitted to access this endpoint because it does not have the required scope 'sharing.write'."
        ));
        // The token-level `missing_scope` JSON keeps its reconnect hint.
        assert!(!permanent_delete_scope_refused(
            400,
            r#"{"error_summary":"missing_scope/..","error":{".tag":"missing_scope","required_scope":"files.permanent_delete"}}"#
        ));
        // A JSON answer that only quotes both phrases is not the refusal.
        assert!(!permanent_delete_scope_refused(
            400,
            r#"{"error_summary":"other/","user_message":"is not permitted to access this endpoint because it does not have the required scope 'files.permanent_delete'"}"#
        ));
        // Neither is a text of another endpoint that quotes the scope.
        assert!(!permanent_delete_scope_refused(
            400,
            "Error in call to API function \"files/delete_v2\": Your app is not permitted to access this endpoint because it does not have the required scope 'files.permanent_delete'."
        ));
        assert!(!PERMANENT_DELETE_SCOPE_REFUSED.contains("1234567"));
        // A team admin can disable permanent deletion on dropbox.com too.
        assert!(PERMANENT_DELETE_SCOPE_REFUSED
            .contains("if the account allows permanent deletion, otherwise ask the team admin"));
    }

    #[test]
    fn dropbox_retry_marker_tail_prefers_body_field() {
        // Body wins over header when both are present.
        let body = r#"{"error":{".tag":"too_many_requests"},"retry_after":45}"#;
        let tail = dropbox_retry_marker_tail(429, body, Some("10")).expect("body field wins");
        assert!(tail.contains("retry-after-secs=45"));
    }

    #[test]
    fn dropbox_retry_marker_tail_falls_back_to_header_when_body_unparseable() {
        let body = "not even JSON";
        let tail = dropbox_retry_marker_tail(429, body, Some("12")).expect("header fallback");
        assert!(tail.contains("retry-after-secs=12"));
    }

    #[test]
    fn dropbox_retry_marker_tail_returns_none_when_not_rate_limited() {
        // 500 with both signals: not a throttle.
        let body = r#"{"retry_after":30}"#;
        assert_eq!(dropbox_retry_marker_tail(500, body, Some("30")), None);
    }

    #[test]
    fn dropbox_retry_marker_tail_returns_none_when_no_hint_anywhere() {
        // 429 but the body field is missing and the header is absent: marker
        // absent → executor falls back to default cooldown.
        assert_eq!(
            dropbox_retry_marker_tail(429, r#"{"error":{}}"#, None),
            None
        );
    }

    // ---------------------------------------------------------------------
    // S2-T02 multipart trait wiring
    // ---------------------------------------------------------------------

    #[test]
    fn dropbox_meta_roundtrip_preserves_session_total_part_path() {
        let meta = DropboxMultipartMeta {
            session_id: "AAAAAAAAAAdwxe5XXXXXX".to_string(),
            total: 524_288_000,
            part: 8_323_073,
            path: "/aeroftp-test/sample.bin".to_string(),
            client_modified: None,
        };
        let encoded = meta.encode();
        let decoded = DropboxMultipartMeta::decode(&encoded).expect("decode");
        assert_eq!(decoded, meta);
    }

    #[test]
    fn dropbox_meta_decode_rejects_garbage() {
        let err = DropboxMultipartMeta::decode("not json").unwrap_err();
        assert!(matches!(err, ProviderError::Other(_)));
    }

    #[test]
    fn dropbox_runner_part_size_returns_constant_chunk_size_for_nonzero_total() {
        // The runner uses `preferred_chunk_size` verbatim, so the helper
        // mirrors `DROPBOX_MULTIPART_PART_SIZE` for any non-zero total.
        // Zero is the sentinel for an empty file (rejected at the trait
        // boundary before the runner ever sees it).
        assert_eq!(dropbox_runner_part_size(0), 0);
        for &total in &[
            1u64,
            DROPBOX_MULTIPART_PART_SIZE - 1,
            DROPBOX_MULTIPART_PART_SIZE,
            DROPBOX_MULTIPART_PART_SIZE + 1,
            DROPBOX_SESSION_THRESHOLD,
            500 * 1024 * 1024,
            10 * 1024 * 1024 * 1024,
        ] {
            assert_eq!(dropbox_runner_part_size(total), DROPBOX_MULTIPART_PART_SIZE);
        }
    }

    #[test]
    fn dropbox_offset_math_covers_500_mib_with_8mib_chunks() {
        // With the runner forwarding `preferred_chunk_size = 8 MiB`,
        // 500 MiB fans into 63 parts: 62 full 8 MiB chunks + a 4 MiB tail.
        let total: u64 = 500 * 1024 * 1024;
        let part = DROPBOX_MULTIPART_PART_SIZE;
        let parts = total.div_ceil(part);
        assert_eq!(parts, 63);
        let mut seen_end: i128 = -1;
        for pn in 1..=parts {
            let offset = (pn - 1) * part;
            let len = part.min(total - offset);
            let end = offset + len - 1;
            assert!(offset as i128 > seen_end);
            seen_end = end as i128;
        }
        assert_eq!(seen_end as u64, total - 1);
    }

    // ---- DAG-P1-05B: HttpClonePool worker promotion ----

    fn demo_cfg() -> DropboxConfig {
        DropboxConfig::new("app-key", "app-secret")
    }

    /// A Dropbox double whose `files/move_v2` answers 409 `to/conflict`, as
    /// Dropbox does for a taken destination, and records every call.
    async fn provider_refusing_moves() -> (
        DropboxProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_refusing_moves_with("file").await
    }

    /// A Dropbox double whose `files/move_v2` answers 409
    /// `to/conflict/{conflict}`, and records every call.
    async fn provider_refusing_moves_with(
        conflict: &'static str,
    ) -> (
        DropboxProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&calls);
        let app = axum::Router::new().fallback(axum::routing::post(
            move |uri: axum::http::Uri| {
                seen.lock().unwrap().push(uri.path().to_string());
                async move {
                    (
                        axum::http::StatusCode::CONFLICT,
                        format!(
                            r#"{{"error":{{".tag":"to","to":{{".tag":"conflict","conflict":{{".tag":"{conflict}"}}}}}},"error_summary":"to/conflict/{conflict}/.."}}"#
                        ),
                    )
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        (provider, calls)
    }

    type DropboxCalls = std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

    /// A Dropbox double for shared links. A create answers `created`
    /// (status, body); without it the file already has a link and a create
    /// answers 409 `shared_link_already_exists`, naming `named` in its
    /// metadata when given. The file's own links are `own` (at
    /// `access_level`) and `second` (at `second_level`, unstated when
    /// `None`); a modify answers with the expiry it was sent. Every call is
    /// recorded as `path body`.
    async fn dropbox_sharing(
        access_level: &'static str,
        second_level: Option<&'static str>,
        created: Option<(u16, &'static str)>,
        named: Option<&'static str>,
    ) -> (DropboxProvider, DropboxCalls) {
        use std::sync::Arc;
        let calls: DropboxCalls = Arc::default();
        let seen = Arc::clone(&calls);
        let second_permissions = match second_level {
            Some(level) => format!(
                r#"{{"link_access_level":{{".tag":"{level}"}},"resolved_visibility":{{".tag":"team_and_password"}}}}"#
            ),
            None => r#"{"resolved_visibility":{".tag":"team_and_password"}}"#.to_string(),
        };
        let app = axum::Router::new().fallback(axum::routing::post(
            move |uri: axum::http::Uri, body: String| {
                let seen = Arc::clone(&seen);
                let second_permissions = second_permissions.clone();
                async move {
                    let sent: serde_json::Value = serde_json::from_str(&body).unwrap();
                    seen.lock().unwrap().push((uri.path().to_string(), sent.clone()));
                    match uri.path() {
                        "/sharing/create_shared_link_with_settings" => match (created, named) {
                            (Some((status, link)), _) => (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                link.to_string(),
                            ),
                            (None, Some(url)) => (
                                axum::http::StatusCode::CONFLICT,
                                format!(
                                    r#"{{"error":{{".tag":"shared_link_already_exists","shared_link_already_exists":{{".tag":"metadata","metadata":{{"url":"{url}","link_permissions":{{}}}}}}}},"error_summary":"shared_link_already_exists/metadata/.."}}"#
                                ),
                            ),
                            (None, None) => (
                                axum::http::StatusCode::CONFLICT,
                                r#"{"error":{".tag":"shared_link_already_exists"},"error_summary":"shared_link_already_exists/.."}"#.to_string(),
                            ),
                        },
                        "/sharing/list_shared_links" if sent["path"] == "/partial.txt" => (
                            axum::http::StatusCode::OK,
                            r#"{"links":[{"url":"https://www.dropbox.com/scl/fi/own","link_permissions":{"link_access_level":{".tag":"viewer"}}}]}"#.to_string(),
                        ),
                        "/sharing/modify_shared_link_settings"
                            if sent["settings"]["link_password"] == "garble-password" =>
                        {
                            (axum::http::StatusCode::OK, "not json".to_string())
                        }
                        // Links without a password, `own` expiring in half an
                        // hour.
                        "/sharing/list_shared_links" if sent["path"] == "/open.txt" => (
                            axum::http::StatusCode::OK,
                            format!(
                                r#"{{"links":[{{"url":"https://www.dropbox.com/scl/fi/own","expires":"{}","link_permissions":{{"link_access_level":{{".tag":"{access_level}"}},"require_password":false}}}},{{"url":"https://www.dropbox.com/scl/fi/second","link_permissions":{}}}],"has_more":false}}"#,
                                (chrono::Utc::now() + chrono::Duration::seconds(1800))
                                    .format("%Y-%m-%dT%H:%M:%SZ"),
                                second_permissions.replace("team_and_password", "public")
                            ),
                        ),
                        // `own` expiring in half an hour, its password not
                        // stated.
                        "/sharing/list_shared_links" if sent["path"] == "/half.txt" => (
                            axum::http::StatusCode::OK,
                            format!(
                                r#"{{"links":[{{"url":"https://www.dropbox.com/scl/fi/own","expires":"{}","link_permissions":{{"link_access_level":{{".tag":"viewer"}}}}}}],"has_more":false}}"#,
                                (chrono::Utc::now() + chrono::Duration::seconds(1800))
                                    .format("%Y-%m-%dT%H:%M:%SZ"),
                            ),
                        ),
                        // A refusal that repeats a link of the file.
                        "/sharing/list_shared_links" if sent["path"] == "/refused.txt" => (
                            axum::http::StatusCode::BAD_REQUEST,
                            r#"{"error_summary":"path/..","error":{".tag":"path"},"links":[{"url":"https://www.dropbox.com/scl/fi/leak?rlkey=LISTEDKEY"}]}"#.to_string(),
                        ),
                        "/sharing/list_shared_links" if sent["path"] == "/more.txt" => (
                            axum::http::StatusCode::OK,
                            r#"{"links":[],"has_more":true}"#.to_string(),
                        ),
                        "/sharing/list_shared_links" => (
                            axum::http::StatusCode::OK,
                            format!(
                                r#"{{"links":[{{"id":"id:file","url":"https://www.dropbox.com/scl/fi/own","expires":"2026-12-01T00:00:00Z","link_permissions":{{"link_access_level":{{".tag":"{access_level}"}},"require_password":true}}}},{{"id":"id:file","url":"https://www.dropbox.com/scl/fi/second","link_permissions":{second_permissions}}}],"has_more":false}}"#
                            ),
                        ),
                        "/sharing/modify_shared_link_settings" => (
                            axum::http::StatusCode::OK,
                            serde_json::json!({
                                "url": sent["url"],
                                "expires": sent["settings"]["expires"],
                                "link_permissions": {
                                    "link_access_level": {".tag": "viewer"},
                                    "require_password": true
                                }
                            })
                            .to_string(),
                        ),
                        // A refusal that repeats the link, `/` escaped.
                        "/sharing/revoke_shared_link"
                            if sent["url"].as_str().unwrap().contains("echo") =>
                        {
                            (
                                axum::http::StatusCode::BAD_REQUEST,
                                format!(
                                    r#"{{"error_summary":"shared_link_access_denied/..","url":"{}"}}"#,
                                    sent["url"].as_str().unwrap().replace('/', "\\/")
                                ),
                            )
                        }
                        "/sharing/revoke_shared_link" => {
                            (axum::http::StatusCode::OK, "null".to_string())
                        }
                        _ => (axum::http::StatusCode::NOT_FOUND, String::new()),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        (provider, calls)
    }

    fn called(calls: &DropboxCalls, path: &str) -> Vec<serde_json::Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, body)| body.clone())
            .collect()
    }

    /// Requested 183 (deep-scan item 52): a file that already has a link gets
    /// the password and expiry asked for on that link, instead of the link as
    /// it was, and the link changed is the one Dropbox names, never the first
    /// listed; its access level, which Dropbox does not change on an
    /// existing link, is never handed out other than asked; only the file's
    /// own links are looked up (a folder's link above it is not the file's);
    /// the password is set without widening who the link is for; and the
    /// link revoked is the one picked, by its URL (every link of a file has
    /// the file's id), which no error repeats.
    #[tokio::test]
    async fn an_existing_dropbox_link_takes_the_settings_asked_for() {
        let restricted = ShareLinkOptions {
            password: Some("pw-long-secret".into()),
            expires_in_secs: Some(3600),
            permissions: None,
        };
        // Unnamed, the only link of the level asked is picked when every
        // other states another level.
        let (mut p, calls) = dropbox_sharing("viewer", Some("editor"), None, None).await;
        let made = p
            .create_share_link("/open.txt", restricted.clone())
            .await
            .unwrap();
        assert_eq!(made.url, "https://www.dropbox.com/scl/fi/own");
        let modify = called(&calls, "/sharing/modify_shared_link_settings");
        assert_eq!(modify.len(), 1);
        assert_eq!(modify[0]["url"], "https://www.dropbox.com/scl/fi/own");
        let settings = &modify[0]["settings"];
        assert_eq!(settings["link_password"], "pw-long-secret");
        assert_eq!(settings["require_password"], true);
        assert_eq!(made.expires_at.as_deref(), settings["expires"].as_str());
        // Neither the access level, which Dropbox does not modify, nor an
        // audience or a visibility, which would widen a team-only link.
        for key in ["access", "audience", "requested_visibility"] {
            assert!(settings.get(key).is_none(), "{key}: {settings}");
        }
        for body in called(&calls, "/sharing/list_shared_links") {
            assert_eq!(body["direct_only"], true, "{body}");
        }

        // The link the conflict names is the one changed, whatever the
        // listing's order.
        let (mut p, calls) = dropbox_sharing(
            "viewer",
            Some("viewer"),
            None,
            Some("https://www.dropbox.com/scl/fi/second"),
        )
        .await;
        p.create_share_link("/open.txt", restricted.clone())
            .await
            .unwrap();
        let modify = called(&calls, "/sharing/modify_shared_link_settings");
        assert_eq!(modify[0]["url"], "https://www.dropbox.com/scl/fi/second");
        // Unnamed, two links of the level asked, or one beside a link of
        // unstated level (Dropbox declares the level optional, so it may be
        // the level asked): none is picked.
        for second in [Some("viewer"), None] {
            for file in ["/a.txt", "/open.txt"] {
                let (mut p, calls) = dropbox_sharing("viewer", second, None, None).await;
                let err = p
                    .create_share_link(file, restricted.clone())
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains("several shared links"),
                    "{second:?} {file}: {err}"
                );
                assert!(called(&calls, "/sharing/modify_shared_link_settings").is_empty());
            }
        }
        // Dropbox shows no link's password: a new one on a link that has one
        // already would look the same applied or not, so it is refused
        // before anything changes.
        let (mut p, calls) = dropbox_sharing("viewer", Some("editor"), None, None).await;
        let err = p
            .create_share_link("/a.txt", restricted.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("has a password already"), "{err}");
        assert!(called(&calls, "/sharing/modify_shared_link_settings").is_empty());
        // A duration no date holds is refused before any request: read as
        // no expiry, it made a permanent link.
        for secs in [u64::MAX, i64::MAX as u64] {
            let (mut p, calls) = dropbox_sharing("viewer", None, None, None).await;
            let err = p
                .create_share_link(
                    "/a.txt",
                    ShareLinkOptions {
                        expires_in_secs: Some(secs),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, ProviderError::InvalidConfig(_)), "{err:?}");
            assert!(calls.lock().unwrap().is_empty(), "{secs}: nothing sent");
        }

        // A plain link asked for: the existing view link as it is.
        let (mut p, calls) = dropbox_sharing("viewer", Some("editor"), None, None).await;
        let made = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap();
        assert_eq!(made.url, "https://www.dropbox.com/scl/fi/own");
        assert_eq!(made.expires_at.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert!(called(&calls, "/sharing/modify_shared_link_settings").is_empty());
        // An edit link beside one of unstated level: the other may be the
        // view link asked for, so the error is the unstated one, and
        // nothing is changed or revoked.
        let (mut p, calls) = dropbox_sharing("editor", None, None, None).await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not say whether"), "{err}");
        assert!(called(&calls, "/sharing/modify_shared_link_settings").is_empty());
        assert!(called(&calls, "/sharing/revoke_shared_link").is_empty());
        // Existing edit links are not handed out for a view link.
        let (mut p, calls) = dropbox_sharing("editor", Some("editor"), None, None).await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("with edit access"), "{err}");
        assert!(called(&calls, "/sharing/modify_shared_link_settings").is_empty());

        // A new link Dropbox reports as open, or does not confirm as
        // protected when read again, or gives no expiry while one was asked,
        // is revoked, not handed out; the password is set without a
        // visibility.
        for (link, missing) in [
            (
                r#"{"url":"https://www.dropbox.com/scl/fi/new","link_permissions":{"link_access_level":{".tag":"viewer"},"require_password":false}}"#,
                "without the password",
            ),
            (
                r#"{"url":"https://www.dropbox.com/scl/fi/new","link_permissions":{"link_access_level":{".tag":"viewer"}}}"#,
                "without the password",
            ),
            (
                r#"{"url":"https://www.dropbox.com/scl/fi/new","link_permissions":{"link_access_level":{".tag":"viewer"},"require_password":true}}"#,
                "without the expiry",
            ),
            (
                r#"{"url":"https://www.dropbox.com/scl/fi/new","expires":"2020-01-01T00:00:00Z","link_permissions":{"link_access_level":{".tag":"viewer"},"require_password":true}}"#,
                "without the expiry",
            ),
            (
                r#"{"url":"https://www.dropbox.com/scl/fi/new","link_permissions":{"link_access_level":{".tag":"editor"},"require_password":true}}"#,
                "without the access asked for",
            ),
            // A level left unstated is no refusal by itself; the expiry
            // still is.
            (
                r#"{"url":"https://www.dropbox.com/scl/fi/new","link_permissions":{"require_password":true}}"#,
                "without the expiry",
            ),
            (
                r#"{"url":"https://www.dropbox.com/scl/fi/new","expires":"2099-01-01T00:00:00Z","link_permissions":{"link_access_level":{".tag":"viewer"},"require_password":true}}"#,
                "without the expiry",
            ),
        ] {
            let (mut p, calls) = dropbox_sharing("viewer", None, Some((200, link)), None).await;
            let err = p
                .create_share_link("/a.txt", restricted.clone())
                .await
                .unwrap_err();
            assert!(err.to_string().contains(missing), "{link}: {err}");
            let revoked = called(&calls, "/sharing/revoke_shared_link");
            assert_eq!(revoked.len(), 1, "{link}");
            assert_eq!(revoked[0]["url"], "https://www.dropbox.com/scl/fi/new");
            let create = called(&calls, "/sharing/create_shared_link_with_settings");
            assert!(create[0]["settings"].get("requested_visibility").is_none());
            assert!(create[0]["settings"]["expires"].is_string(), "{link}");
        }
        // A view link whose level neither answer states is the view link
        // asked for: handed out, not revoked.
        let within = (chrono::Utc::now() + chrono::Duration::seconds(1800))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let unstated: &'static str = Box::leak(
            format!(r#"{{"url":"https://www.dropbox.com/scl/fi/new","expires":"{within}","link_permissions":{{"require_password":true}}}}"#)
                .into_boxed_str(),
        );
        let (mut p, calls) = dropbox_sharing("viewer", None, Some((200, unstated)), None).await;
        let made = p
            .create_share_link("/a.txt", restricted.clone())
            .await
            .unwrap();
        assert_eq!(made.url, "https://www.dropbox.com/scl/fi/new");
        assert!(called(&calls, "/sharing/revoke_shared_link").is_empty());
        // Edit access is handed out only when Dropbox states it.
        let (mut p, calls) = dropbox_sharing(
            "viewer",
            None,
            Some((
                200,
                r#"{"url":"https://www.dropbox.com/scl/fi/new","link_permissions":{}}"#,
            )),
            None,
        )
        .await;
        let err = p
            .create_share_link(
                "/a.txt",
                ShareLinkOptions {
                    permissions: Some("edit".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("a stated access level"), "{err}");
        assert_eq!(called(&calls, "/sharing/revoke_shared_link").len(), 1);
        // The answer says the password is on and leaves the expiry out; the
        // listed row has the expiry but the password off. Two views of the
        // link: it is revoked, not handed out on the answer's password and
        // the row's expiry.
        let (mut p, calls) = dropbox_sharing(
            "viewer",
            None,
            Some((
                200,
                r#"{"url":"https://www.dropbox.com/scl/fi/own","link_permissions":{"link_access_level":{".tag":"viewer"},"require_password":true}}"#,
            )),
            None,
        )
        .await;
        let err = p
            .create_share_link("/open.txt", restricted.clone())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("settings its two answers agree on"),
            "{err}"
        );
        assert_eq!(called(&calls, "/sharing/revoke_shared_link").len(), 1);
        // The answer says the password is on and leaves the expiry out; the
        // listed row has the expiry and does not state the password. The
        // password and the expiry come from one answer, and the row's does
        // not confirm the password: revoked, not handed out.
        let (mut p, calls) = dropbox_sharing(
            "viewer",
            None,
            Some((
                200,
                r#"{"url":"https://www.dropbox.com/scl/fi/own","link_permissions":{"link_access_level":{".tag":"viewer"},"require_password":true}}"#,
            )),
            None,
        )
        .await;
        let err = p
            .create_share_link("/half.txt", restricted.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without the password"), "{err}");
        assert_eq!(called(&calls, "/sharing/revoke_shared_link").len(), 1);
        // A protection the answer does not state, confirmed by the listing.
        let (mut p, _) = dropbox_sharing(
            "viewer",
            None,
            Some((
                200,
                r#"{"url":"https://www.dropbox.com/scl/fi/own","link_permissions":{}}"#,
            )),
            None,
        )
        .await;
        let password_only = ShareLinkOptions {
            password: Some("pw-long-secret".into()),
            ..Default::default()
        };
        p.create_share_link("/a.txt", password_only).await.unwrap();
        // Dropbox repeating the refused password: not in the error.
        let (mut p, _) = dropbox_sharing(
            "viewer",
            None,
            Some((400, r#"{"error_summary":"settings_error/invalid_settings","user_message":"pw-long-secret"}"#)),
            None,
        )
        .await;
        let err = p
            .create_share_link("/a.txt", restricted.clone())
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("long-secret"), "{err}");

        // A password the answer says is off is final, even when the listed
        // row (here `own`, protected) says otherwise.
        let (mut p, calls) = dropbox_sharing(
            "viewer",
            None,
            Some((
                200,
                r#"{"url":"https://www.dropbox.com/scl/fi/own","link_permissions":{"require_password":false}}"#,
            )),
            None,
        )
        .await;
        let err = p
            .create_share_link(
                "/a.txt",
                ShareLinkOptions {
                    password: Some("pw-long-secret".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without the password"), "{err}");
        assert!(called(&calls, "/sharing/list_shared_links").is_empty());
        // A modify Dropbox accepted with an answer that cannot be read: the
        // existing link may have changed, and it is not revoked.
        let (mut p, calls) = dropbox_sharing("viewer", Some("editor"), None, None).await;
        let err = p
            .create_share_link(
                "/open.txt",
                ShareLinkOptions {
                    password: Some("garble-password".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("may have changed"), "{err}");
        assert!(called(&calls, "/sharing/revoke_shared_link").is_empty());
        // An answer Dropbox accepted but that cannot be read: a link may
        // exist, and none is revoked blind.
        let (mut p, calls) = dropbox_sharing("viewer", None, Some((200, "not json")), None).await;
        let err = p
            .create_share_link("/a.txt", restricted.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("may have been made"), "{err}");
        assert!(called(&calls, "/sharing/revoke_shared_link").is_empty());
        // Another 409 that merely holds the phrase changes no link.
        let (mut p, calls) = dropbox_sharing(
            "viewer",
            None,
            Some((
                409,
                r#"{"error":{".tag":"settings_error"},"user_message":"not shared_link_already_exists"}"#,
            )),
            None,
        )
        .await;
        assert!(p
            .create_share_link("/a.txt", restricted.clone())
            .await
            .is_err());
        assert!(called(&calls, "/sharing/list_shared_links").is_empty());
        assert!(called(&calls, "/sharing/modify_shared_link_settings").is_empty());
        // A named link whose access neither the answer nor the listing
        // states is not handed out, and nothing tells the user to revoke a
        // link its recipients may be using: it is left as it is.
        let (mut p, calls) = dropbox_sharing(
            "viewer",
            None,
            None,
            Some("https://www.dropbox.com/scl/fi/ghost"),
        )
        .await;
        let err = p
            .create_share_link("/a.txt", ShareLinkOptions::default())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("does not say whether") && !err.to_string().contains("revoke"),
            "{err}"
        );
        assert!(called(&calls, "/sharing/modify_shared_link_settings").is_empty());
        // The root is no item: nothing is listed, made or revoked for it.
        let (mut p, calls) = dropbox_sharing("viewer", None, None, None).await;
        for root in ["/", ""] {
            assert!(matches!(
                p.remove_share_link(root).await,
                Err(ProviderError::InvalidPath(_))
            ));
            assert!(matches!(
                p.create_share_link(root, ShareLinkOptions::default()).await,
                Err(ProviderError::InvalidPath(_))
            ));
        }
        assert!(calls.lock().unwrap().is_empty(), "root: nothing sent");
        // A listing in part, or one that does not say it is whole, picks and
        // revokes nothing.
        assert!(p.list_share_links("/more.txt").await.is_err());
        assert!(p.remove_share_link("/more.txt").await.is_err());
        assert!(p.remove_share_link("/partial.txt").await.is_err());
        assert!(called(&calls, "/sharing/revoke_shared_link").is_empty());
        // A refused revoke repeating the link does not show it.
        let err = p
            .revoke_shared_link("https://www.dropbox.com/scl/fi/echo?rlkey=SECRETKEY")
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("SECRETKEY"), "{err}");
        // A refused listing repeating a link: only its status and tag.
        let err = p.list_share_links("/refused.txt").await.unwrap_err();
        assert!(!err.to_string().contains("LISTEDKEY"), "{err}");
        assert!(!err.to_string().contains("scl/fi"), "{err}");
        assert!(err.to_string().contains("(path)"), "{err}");

        // Listed by URL, with the protection either field reports; revoked by
        // that URL; the file id, shared by both links, picks neither, and the
        // refusal names no URL.
        let (mut p, calls) = dropbox_sharing("viewer", None, None, None).await;
        let listed = p.list_share_links("/a.txt").await.unwrap();
        let ids: Vec<_> = listed.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "https://www.dropbox.com/scl/fi/own",
                "https://www.dropbox.com/scl/fi/second"
            ]
        );
        assert!(listed.iter().all(|l| l.password_protected));
        p.remove_share_link_by_id("/a.txt", "https://www.dropbox.com/scl/fi/second")
            .await
            .unwrap();
        let err = p
            .remove_share_link_by_id("/a.txt", "https://www.dropbox.com/scl/fi/gone")
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::NotFound(_)), "{err:?}");
        assert!(!err.to_string().contains("scl/fi"), "{err}");
        assert!(p
            .remove_share_link_by_id("/a.txt", "id:file")
            .await
            .is_err());
        let revoked = called(&calls, "/sharing/revoke_shared_link");
        assert_eq!(revoked.len(), 1);
        assert_eq!(revoked[0]["url"], "https://www.dropbox.com/scl/fi/second");
        // Unsharing the file revokes every link of it.
        let (mut p, calls) = dropbox_sharing("viewer", Some("editor"), None, None).await;
        p.remove_share_link("/a.txt").await.unwrap();
        let revoked: Vec<_> = called(&calls, "/sharing/revoke_shared_link")
            .into_iter()
            .map(|body| body["url"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            revoked,
            [
                "https://www.dropbox.com/scl/fi/own",
                "https://www.dropbox.com/scl/fi/second"
            ]
        );
    }

    /// Round 2 of the 4.2.1 review: `rmdir` was `delete`, which Dropbox
    /// runs on a folder with everything in it. The folder is listed first:
    /// one that holds anything is refused, with no `delete_v2` sent.
    #[tokio::test]
    async fn rmdir_lists_the_folder_and_refuses_one_that_holds_anything() {
        use std::sync::{Arc, Mutex};
        for (entries, expect_refusal) in [
            (
                r#"[{".tag":"file","name":"a.txt","path_display":"/d/a.txt","size":1}]"#,
                true,
            ),
            ("[]", false),
        ] {
            let calls: Arc<Mutex<Vec<String>>> = Arc::default();
            let seen = Arc::clone(&calls);
            let app =
                axum::Router::new().fallback(axum::routing::post(move |uri: axum::http::Uri| {
                    seen.lock().unwrap().push(uri.path().to_string());
                    async move {
                        let body = if uri.path() == "/files/list_folder" {
                            format!(r#"{{"entries":{entries},"cursor":"c","has_more":false}}"#)
                        } else {
                            "{}".to_string()
                        };
                        ([("content-type", "application/json")], body)
                    }
                }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.ok() });
            let mut provider = fixture_connected();
            provider.content_base_override = Some(format!("http://{addr}"));
            let outcome = provider.rmdir("/d").await;
            let calls = calls.lock().unwrap();
            if expect_refusal {
                assert!(
                    matches!(outcome, Err(ProviderError::DirectoryNotEmpty(_))),
                    "{outcome:?}"
                );
                assert!(!calls.iter().any(|c| c == "/files/delete_v2"), "{calls:?}");
            } else {
                outcome.expect("an empty folder goes");
                assert!(calls.iter().any(|c| c == "/files/delete_v2"), "{calls:?}");
            }
        }
    }

    /// Dropbox refuses a move onto a taken name with 409 `to/conflict`,
    /// which reached the caller as a generic error (CLI exit 99, live on
    /// 2026-09-26) instead of AlreadyExists (exit 9).
    #[tokio::test]
    async fn a_move_dropbox_refuses_for_a_taken_name_is_already_exists() {
        let (mut provider, _) = provider_refusing_moves().await;
        let outcome = provider.rename("/a.txt", "/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
    }

    /// `to/conflict/file_ancestor` says a parent of the destination is a
    /// file, not that the name is taken: it is not AlreadyExists (exit 9),
    /// which tells the caller that something sits at the destination.
    #[tokio::test]
    async fn a_file_where_a_parent_folder_should_be_is_not_a_taken_name() {
        let (mut provider, _) = provider_refusing_moves_with("file_ancestor").await;
        let outcome = provider.rename("/a.txt", "/f/b.txt").await;
        assert!(
            outcome.is_err() && !matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
    }

    /// A move onto its own path is a no-op everywhere else; Dropbox refused
    /// it (live on 2026-09-26). Nothing is sent.
    #[tokio::test]
    async fn a_rename_onto_its_own_path_sends_nothing() {
        let (mut provider, calls) = provider_refusing_moves().await;
        provider.rename("/a.txt", "/a.txt").await.expect("no-op");
        {
            let seen_calls = calls.lock().unwrap().clone();
            assert!(seen_calls.is_empty(), "{:?}", seen_calls);
        }
    }

    /// A Dropbox double that keeps `items` (path, content, is a folder) in
    /// memory: `get_metadata` finds them, `move_v2` moves one (409
    /// `to/conflict` onto a taken path, 500 for a source named `locked`),
    /// `delete_v2` removes one. Returns a provider on it, the items, and every
    /// change as `move FROM TO` or `delete PATH`.
    #[allow(clippy::type_complexity)]
    async fn provider_on_dropbox_items(
        items: &[(&str, &str, bool)],
    ) -> (
        DropboxProvider,
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, (String, bool)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let store: Arc<Mutex<std::collections::BTreeMap<String, (String, bool)>>> =
            Arc::new(Mutex::new(
                items
                    .iter()
                    .map(|(path, content, dir)| (path.to_string(), (content.to_string(), *dir)))
                    .collect(),
            ));
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let (items, seen) = (Arc::clone(&store), Arc::clone(&changes));
        let app = axum::Router::new().fallback(axum::routing::post(
            move |uri: axum::http::Uri, body: String| {
                let (items, seen) = (Arc::clone(&items), Arc::clone(&seen));
                async move {
                    let args: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let arg = |key: &str| args[key].as_str().unwrap_or("").to_string();
                    let refused = |status: u16, summary: &str| {
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            format!(r#"{{"error_summary":"{summary}","error":{{}}}}"#),
                        )
                            .into_response()
                    };
                    let mut items = items.lock().unwrap();
                    match uri.path() {
                        "/files/get_metadata" => match items.get(&arg("path")) {
                            Some((_, dir)) => {
                                let path = arg("path");
                                axum::Json(serde_json::json!({
                                    ".tag": if *dir { "folder" } else { "file" },
                                    "name": path.rsplit('/').next().unwrap(),
                                    "path_display": path,
                                }))
                                .into_response()
                            }
                            None => refused(409, "path/not_found/.."),
                        },
                        "/files/move_v2" => {
                            let (from, to) = (arg("from_path"), arg("to_path"));
                            if from.contains("locked") {
                                return refused(500, "internal_error/..");
                            }
                            if items.contains_key(&to) {
                                return refused(409, "to/conflict/file/..");
                            }
                            let Some(item) = items.remove(&from) else {
                                return refused(409, "from_lookup/not_found/..");
                            };
                            items.insert(to.clone(), item);
                            seen.lock().unwrap().push(format!("move {from} {to}"));
                            axum::Json(serde_json::json!({})).into_response()
                        }
                        "/files/delete_v2" => {
                            items.remove(&arg("path"));
                            seen.lock().unwrap().push(format!("delete {}", arg("path")));
                            axum::Json(serde_json::json!({})).into_response()
                        }
                        other => refused(400, other),
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        (provider, store, changes)
    }

    /// `move_v2` never overwrites, so the replace behind CLI `edit` and the
    /// served WebDAV MOVE with `Overwrite: T` was the rename, which Dropbox
    /// refuses onto the file it is meant to replace (409, live on
    /// 2026-09-26). It now sets the old file aside, moves the new one in and
    /// deletes the one set aside.
    #[tokio::test]
    async fn a_replace_sets_the_old_file_aside_moves_the_new_one_in_then_deletes_it() {
        let (mut provider, store, changes) =
            provider_on_dropbox_items(&[("/a.txt", "A", false), ("/b.txt", "B", false)]).await;
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        let changes = changes.lock().unwrap().clone();
        assert_eq!(changes.len(), 3, "{changes:?}");
        assert!(
            changes[0].starts_with("move /b.txt /.aeroftp-replaced-")
                && changes[0].ends_with(".b.txt"),
            "{changes:?}"
        );
        assert_eq!(changes[1], "move /a.txt /b.txt");
        assert!(
            changes[2].starts_with("delete /.aeroftp-replaced-") && changes[2].ends_with(".b.txt"),
            "{changes:?}"
        );
        let store = store.lock().unwrap().clone();
        assert_eq!(store.len(), 1, "{store:?}");
        assert_eq!(store["/b.txt"].0, "A");
    }

    /// A name Dropbox cannot store as it is (here a trailing space, stored as
    /// `b\u{2420}`) was encoded once by the replace and once more by every
    /// call it made: the look found nothing, and the file went to a third
    /// name while `b ` kept its old content.
    #[tokio::test]
    async fn a_replace_encodes_a_restricted_name_once() {
        let (mut provider, store, _) =
            provider_on_dropbox_items(&[("/a.txt", "A", false), ("/b\u{2420}", "B", false)]).await;
        provider.replace("/a.txt", "/b ").await.expect("replace");
        let store = store.lock().unwrap().clone();
        assert_eq!(store.len(), 1, "{store:?}");
        assert_eq!(store["/b\u{2420}"].0, "A");
    }

    /// When the new file cannot be moved in, the one set aside gets its name
    /// back and the refusal is reported: nothing is lost and nothing moved.
    #[tokio::test]
    async fn a_replace_whose_move_in_fails_puts_the_old_file_back() {
        let (mut provider, store, _) =
            provider_on_dropbox_items(&[("/locked.txt", "L", false), ("/b.txt", "B", false)]).await;
        let outcome = provider.replace("/locked.txt", "/b.txt").await;
        assert!(outcome.is_err(), "{outcome:?}");
        let store = store.lock().unwrap().clone();
        assert_eq!(store.len(), 2, "{store:?}");
        assert_eq!(store["/b.txt"].0, "B");
        assert_eq!(store["/locked.txt"].0, "L");
    }

    /// A replace puts a file in place of a file: onto a folder nothing is
    /// moved.
    #[tokio::test]
    async fn a_replace_across_file_and_folder_moves_nothing() {
        let (mut provider, _, changes) =
            provider_on_dropbox_items(&[("/a.txt", "A", false), ("/d", "", true)]).await;
        let outcome = provider.replace("/a.txt", "/d").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
    }

    /// The replace sets the old item aside, so the name is empty for a
    /// moment: no atomic replace is claimed, and the callers that need one
    /// refuse before they write.
    #[tokio::test]
    async fn dropbox_does_not_claim_an_atomic_replace() {
        let mut provider = fixture_connected();
        assert!(!provider.supports_atomic_replace().await.unwrap());
        assert!(provider.replace_sets_aside());
    }

    /// Upload a 300 KB file through `files/upload` to a local fixture
    /// answering `status`; returns the outcome and the progress updates.
    async fn simple_upload_against_fixture(
        status: u16,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, temp_file, Route};
        let (base, server) = serve(vec![Route::post("/files/upload", status, "{}")]).await;
        let mut provider = fixture_connected();
        provider.content_base_override = Some(base);
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// #368: the simple upload, every file up to 150 MB, reported nothing at
    /// all, not even the total. The bar now follows the bytes going out and
    /// reaches 100 only on success.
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

    fn fixture_connected() -> DropboxProvider {
        let mut p = DropboxProvider::connected_for_test(demo_cfg());
        p.test_access_token = Some("fixture-token".to_string());
        p
    }

    #[tokio::test]
    async fn trash_revision_http_flow_keeps_unknowns_and_restores_a_recoverable_file() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::{json, Value};
        let app = Router::new()
            .route("/files/list_folder", post(|| async {
                Json(json!({"entries":[
                    {".tag":"deleted","name":"file.txt","path_display":"/file.txt"},
                    {".tag":"deleted","name":"folder","path_display":"/folder"},
                    {".tag":"deleted","name":"unknown","path_display":"/unknown"}
                ],"cursor":"done","has_more":false}))
            }))
            .route("/files/list_revisions", post(|Json(request): Json<Value>| async move {
                assert_eq!(request["include_restorable_info"], true);
                match request["path"].as_str().unwrap() {
                    "/folder" => (StatusCode::CONFLICT, Json(json!({"error":{".tag":"path","path":{".tag":"not_file"}}}))),
                    "/unknown" => (StatusCode::CONFLICT, Json(json!({"error":{".tag":"path","path":{".tag":"not_found"}}}))),
                    "/file.txt" => (StatusCode::OK, Json(json!({"is_deleted":true,"has_more":false,"entries":[{"rev":"expired","is_restorable":false},{"rev":"good","size":7,"is_restorable":true}]}))),
                    _ => panic!("unexpected path"),
                }
            }))
            .route("/files/restore", post(|Json(request): Json<Value>| async move {
                assert_eq!(request["path"], "/file.txt");
                assert_eq!(request["rev"], "good");
                Json(json!({"rev":"good"}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let entries = provider.list_deleted("/").await.unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].metadata["rev"], "good");
        assert!(entries[1].is_dir);
        assert_eq!(entries[2].metadata["trash_kind"], "unknown");
        provider
            .restore_file("/file.txt", "stale-rev")
            .await
            .unwrap();
        assert!(provider
            .restore_file("/folder", "")
            .await
            .unwrap_err()
            .to_string()
            .contains("dropbox.com"));
        server.abort();
    }

    #[tokio::test]
    async fn a_throttled_revision_probe_fails_the_listing_instead_of_labelling_unknown() {
        // Before the fix every probe error became `trash_kind: "unknown"`, so a
        // 429 arrived at the UI as a successful list with a permanent-looking
        // label on a row that Dropbox had simply refused to describe.
        use axum::{
            http::{header::RETRY_AFTER, StatusCode},
            routing::post,
            Json, Router,
        };
        use serde_json::{json, Value};
        let app = Router::new()
            .route(
                "/files/list_folder",
                post(|| async {
                    Json(json!({"entries":[
                    {".tag":"deleted","name":"file.txt","path_display":"/file.txt"},
                    {".tag":"deleted","name":"busy","path_display":"/busy"}
                ],"cursor":"done","has_more":false}))
                }),
            )
            .route(
                "/files/list_revisions",
                post(|Json(request): Json<Value>| async move {
                    match request["path"].as_str().unwrap() {
                        "/busy" => (
                            StatusCode::TOO_MANY_REQUESTS,
                            [(RETRY_AFTER, "7")],
                            Json(json!({"error":{".tag":"too_many_requests"},"retry_after":7})),
                        ),
                        _ => (
                            StatusCode::OK,
                            [(RETRY_AFTER, "0")],
                            Json(json!({"is_deleted":true,"has_more":false,"entries":[
                                {"rev":"good","size":7,"is_restorable":true}
                            ]})),
                        ),
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        // An empty budget refuses the 7 s hint at once: the test does not
        // sleep through it, and the hint must still ride along.
        provider.trash_throttle_budget = Some(std::time::Duration::ZERO);
        let err = provider
            .list_deleted("/")
            .await
            .expect_err("a throttled probe must not be reported as a complete listing");
        let text = err.to_string();
        assert!(text.contains("throttled"), "{text}");
        // The retry hint rides along so the adaptive layer can pace the retry.
        assert!(
            text.contains(&crate::transfer_dag::adaptive::embed_retry_after_marker(7)),
            "{text}"
        );
        server.abort();
    }

    /// A deleted file still lists the revisions it can be restored from:
    /// its metadata is read with include_deleted, and row 0 is the deletion,
    /// never its newest revision labelled current.
    #[tokio::test]
    async fn a_deleted_dropbox_file_lists_its_revisions_after_the_deletion() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::{json, Value};
        let app = Router::new()
            .route(
                "/files/list_revisions",
                post(|| async {
                    Json(json!({"is_deleted":true,"has_more":false,"entries":[
                        {"rev":"r1","size":3,"server_modified":"2026-01-01T00:00:00Z"},
                        {"rev":"r2","size":5,"server_modified":"2026-01-02T00:00:00Z"}
                    ]}))
                }),
            )
            .route(
                "/files/get_metadata",
                post(|Json(request): Json<Value>| async move {
                    if request["include_deleted"] == json!(true) {
                        (
                            StatusCode::OK,
                            Json(json!({".tag":"deleted","name":"gone.txt","path_display":"/gone.txt"})),
                        )
                    } else {
                        (
                            StatusCode::CONFLICT,
                            Json(json!({"error_summary":"path/not_found/","error":{".tag":"path"}})),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let versions = provider.list_versions("/gone.txt").await.expect("versions");
        server.abort();
        let rows: Vec<(&str, bool)> = versions
            .iter()
            .map(|v| (v.id.as_str(), v.deleted))
            .collect();
        assert_eq!(rows, [("current", true), ("r2", false), ("r1", false)]);
    }

    /// A deleted file's history is read by path and paged with
    /// `before_rev`: a revision on the second page is listed, each page
    /// asked before the last revision of the one before; a page that says
    /// more follow and names no revision fails the listing.
    #[tokio::test]
    async fn a_deleted_dropbox_file_lists_the_revisions_of_every_page() {
        use axum::{routing::post, Json, Router};
        use serde_json::{json, Value};
        let asked: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let log = std::sync::Arc::clone(&asked);
        let app = Router::new()
            .route(
                "/files/list_revisions",
                post(move |Json(request): Json<Value>| {
                    let log = std::sync::Arc::clone(&log);
                    async move {
                        log.lock().unwrap().push(request.clone());
                        let rev = |r: &str, day: u8| {
                            json!({"rev": r, "size": 3,
                            "server_modified": format!("2026-01-{day:02}T00:00:00Z")})
                        };
                        Json(
                            match (request["path"].as_str(), request["before_rev"].as_str()) {
                                (Some("/stuck.txt"), _) => {
                                    json!({"is_deleted":true,"has_more":true,"entries":[]})
                                }
                                (Some("/unsaid.txt"), _) => {
                                    json!({"is_deleted":true,"entries":[rev("r9", 9)]})
                                }
                                (Some("/bare.txt"), None) => json!({"is_deleted":true,
                                "has_more":true,"entries":[rev("r8", 8)]}),
                                (Some("/bare.txt"), _) => json!({"has_more":false}),
                                (_, None) => json!({"is_deleted":true,"has_more":true,
                                "entries":[rev("r3", 3), rev("r2", 2)]}),
                                (_, Some("r2")) => json!({"is_deleted":true,"has_more":false,
                                "entries":[rev("r1", 1)]}),
                                _ => json!({"is_deleted":true,"has_more":false,"entries":[]}),
                            },
                        )
                    }
                }),
            )
            .route(
                "/files/get_metadata",
                post(|| async { Json(json!({".tag":"deleted","name":"gone.txt"})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let versions = provider.list_versions("/gone.txt").await.expect("versions");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["current", "r3", "r2", "r1"]);
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 2);
            assert_eq!(asked[1]["before_rev"], "r2");
            assert_eq!(asked[1]["path"], "/gone.txt");
        }
        let stuck = provider.list_versions("/stuck.txt").await;
        for unsaid in ["/unsaid.txt", "/bare.txt"] {
            let outcome = provider.list_versions(unsaid).await;
            assert!(
                matches!(&outcome, Err(ProviderError::ParseError(m)) if m.contains("may be incomplete")),
                "{unsaid}: {outcome:?}"
            );
        }
        server.abort();
        assert!(
            matches!(&stuck, Err(ProviderError::ParseError(m)) if m.contains("named none")),
            "{stuck:?}"
        );
    }

    /// The current revision is the file itself: its restore is refused
    /// before files/restore, a past revision still goes there.
    #[tokio::test]
    async fn a_dropbox_restore_of_the_current_revision_is_refused_before_any_call() {
        use axum::{routing::post, Json, Router};
        use serde_json::json;
        let restores = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = restores.clone();
        let app = Router::new()
            .route(
                "/files/list_revisions",
                post(|| async {
                    Json(json!({"is_deleted":false,"has_more":false,"entries":[
                        {"rev":"r1","size":3,"server_modified":"2026-01-01T00:00:00Z"},
                        {"rev":"r2","size":5,"server_modified":"2026-01-02T00:00:00Z"}
                    ]}))
                }),
            )
            .route(
                "/files/get_metadata",
                post(|| async {
                    Json(json!({".tag":"file","name":"f.txt","path_display":"/f.txt","rev":"r2","size":5,"server_modified":"2026-01-02T00:00:00Z"}))
                }),
            )
            .route(
                "/files/restore",
                post(move |Json(request): Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(request["rev"].as_str().unwrap_or("").to_string());
                        Json(json!({".tag":"file","name":"f.txt","path_display":"/f.txt","rev":"r3","size":3}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let refused = provider.restore_version("/f.txt", "r2").await;
        let restored = provider.restore_version("/f.txt", "r1").await;
        server.abort();
        assert!(
            matches!(&refused, Err(ProviderError::NotSupported(m)) if m.contains("already the current")),
            "{refused:?}"
        );
        // The double lists the earlier current contents after the restore it
        // answered with success: the request went out, and the restore is not
        // reported done.
        assert!(
            matches!(&restored, Err(ProviderError::TransferFailed(m)) if m.contains("list its versions again")),
            "{restored:?}"
        );
        assert_eq!(*restores.lock().unwrap(), ["r1"]);
    }

    /// The version paths of Dropbox: a listing whose revisions belong to
    /// another file than the metadata is refused; a deleted file's top row
    /// carries the deletion time Dropbox gave and is refused locally for
    /// download and restore; an endless metadata answer ends in an error.
    #[tokio::test]
    async fn dropbox_versions_describe_one_file_and_read_bounded_metadata() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::{json, Value};
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let app = Router::new()
            .route(
                "/files/list_revisions",
                post(|Json(request): Json<Value>| async move {
                    match request["path"].as_str().unwrap_or("") {
                        "/d.txt" => Json(json!({"is_deleted":true,"has_more":false,
                            "server_deleted":"2026-09-06T00:00:00Z",
                            "entries":[{"rev":"d1","size":3,"server_modified":"2026-09-01T00:00:00Z"}]})),
                        _ => Json(json!({"is_deleted":false,"has_more":false,
                            "entries":[{"id":"id:OLD","rev":"o1","size":3,"server_modified":"2026-09-01T00:00:00Z"}]})),
                    }
                }),
            )
            .route(
                "/files/get_metadata",
                post(move |Json(request): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        let path = request["path"].as_str().unwrap_or("").to_string();
                        seen.lock().unwrap().push(path.clone());
                        match path.as_str() {
                            "/d.txt" => (StatusCode::OK, json!({".tag":"deleted","name":"d.txt"}).to_string()),
                            "/big.txt" => (
                                StatusCode::OK,
                                " ".repeat(super::super::VERSION_LISTING_MAX_BYTES as usize + 1),
                            ),
                            _ => (
                                StatusCode::OK,
                                json!({".tag":"file","name":"r.txt","id":"id:NEW","rev":"n1","size":5,
                                    "server_modified":"2026-09-02T00:00:00Z"})
                                .to_string(),
                            ),
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));

        let replaced = provider.list_versions("/r.txt").await;
        assert!(
            matches!(&replaced, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{replaced:?}"
        );
        let deleted = provider.list_versions("/d.txt").await.expect("history");
        assert_eq!(deleted[0].id, super::super::CURRENT_VERSION_ID);
        assert!(deleted[0].deleted);
        assert_eq!(deleted[0].modified.as_deref(), Some("2026-09-06T00:00:00Z"));
        let endless = provider.list_versions("/big.txt").await;
        assert!(
            matches!(&endless, Err(ProviderError::TransferFailed(m)) if m.contains("MB")),
            "{endless:?}"
        );

        let before = calls.lock().unwrap().len();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("d.txt");
        let download = provider
            .download_version(
                "/d.txt",
                super::super::CURRENT_VERSION_ID,
                out.to_str().unwrap(),
            )
            .await;
        let restore = provider
            .restore_version("/d.txt", super::super::CURRENT_VERSION_ID)
            .await;
        server.abort();
        for refused in [&download, &restore] {
            assert!(
                matches!(refused, Err(ProviderError::NotSupported(m)) if m.contains("deletion")),
                "{refused:?}"
            );
        }
        assert_eq!(calls.lock().unwrap().len(), before);
        assert!(!out.exists());
    }

    /// A revision answered 206 is a part, not the revision: nothing is
    /// written and the destination keeps its bytes; a 200 is written.
    #[tokio::test]
    async fn a_dropbox_revision_answered_206_leaves_the_destination() {
        use axum::response::IntoResponse;
        let app = axum::Router::new().route(
            "/files/download",
            axum::routing::post(|headers: axum::http::HeaderMap| async move {
                let arg = headers
                    .get("Dropbox-API-Arg")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                if arg.contains("rev:part") {
                    (
                        axum::http::StatusCode::PARTIAL_CONTENT,
                        [("content-range", "bytes 0-1/5")],
                        "wh",
                    )
                        .into_response()
                } else {
                    "whole".into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.txt");
        std::fs::write(&out, "mine").unwrap();
        let to = out.to_str().unwrap();
        let partial = provider.download_version("/a.txt", "part", to).await;
        assert!(partial.is_err(), "{partial:?}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
        provider
            .download_version("/a.txt", "r200", to)
            .await
            .expect("a whole revision");
        server.abort();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "whole");
    }

    /// A live file's history is asked by its id: by path Dropbox also answers
    /// the revisions of an earlier file that had the path (deleted, then made
    /// again), which is no concurrent change and lists. A file put at the
    /// path while the history was read (another id after it) is refused.
    #[tokio::test]
    async fn a_reused_dropbox_path_lists_by_id_and_a_replacement_meanwhile_is_refused() {
        use axum::{routing::post, Json, Router};
        use serde_json::{json, Value};
        let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = reads.clone();
        let app = Router::new()
            .route(
                "/files/list_revisions",
                post(|Json(request): Json<Value>| async move {
                    let rev = |id: &str, rev: &str| {
                        json!({"id":id,"rev":rev,"size":3,"server_modified":"2026-09-01T00:00:00Z"})
                    };
                    match (request["mode"].as_str(), request["path"].as_str().unwrap_or("")) {
                        (Some("id"), id) => Json(json!({"is_deleted":false,"has_more":false,"entries":[rev(id, "n2"), rev(id, "n1")]})),
                        // By path: the earlier file's revisions as well.
                        _ => Json(json!({"is_deleted":false,"has_more":false,"entries":[rev("id:F", "n2"), rev("id:OLD", "o1")]})),
                    }
                }),
            )
            .route(
                "/files/get_metadata",
                post(move |Json(request): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        let path = request["path"].as_str().unwrap_or("").to_string();
                        let n = {
                            let mut reads = seen.lock().unwrap();
                            reads.push(path.clone());
                            reads.iter().filter(|p| **p == path).count()
                        };
                        // /back.txt is deleted at its first read and a file
                        // again after its history.
                        if path == "/back.txt" && n == 1 {
                            return Json(json!({".tag":"deleted","name":"back.txt"}));
                        }
                        // /swap.txt names id:G from its second read on.
                        let id = if path == "/swap.txt" && n > 1 { "id:G" } else { "id:F" };
                        Json(json!({".tag":"file","name":"f.txt","id":id,"rev":"n2","size":3,
                            "server_modified":"2026-09-01T00:00:00Z"}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let reused = provider.list_versions("/f.txt").await;
        let swapped = provider.list_versions("/swap.txt").await;
        let back = provider.list_versions("/back.txt").await;
        server.abort();
        let ids: Vec<String> = reused
            .expect("a reused path lists")
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(ids, ["n2", "n1"]);
        assert!(
            matches!(&swapped, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{swapped:?}"
        );
        assert!(
            matches!(&back, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
            "{back:?}"
        );
    }

    /// files/list_revisions answers at most 100 revisions: one it leaves out
    /// is read by itself (`rev:` metadata) and restored when it is a revision
    /// of this file; a revision of another file, or one Dropbox does not
    /// hold, is refused before files/restore.
    #[tokio::test]
    async fn a_dropbox_revision_outside_the_listed_window_is_restored() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::{json, Value};
        let restores = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = restores.clone();
        let restored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (listed, made) = (restored.clone(), restored.clone());
        let file = |rev: &str, size: u64, id: &str| {
            json!({".tag":"file","name":"f.txt","path_lower":"/f.txt","path_display":"/f.txt",
                "id":id,"rev":rev,"size":size,"server_modified":"2026-01-05T00:00:00Z"})
        };
        let app = Router::new()
            .route(
                "/files/list_revisions",
                post(move || {
                    let listed = listed.clone();
                    async move {
                        // The window: r1 is older than the revisions answered.
                        let mut entries = vec![
                            json!({"rev":"r2","size":5,"server_modified":"2026-01-02T00:00:00Z"}),
                            json!({"rev":"r3","size":7,"server_modified":"2026-01-03T00:00:00Z"}),
                        ];
                        if listed.load(std::sync::atomic::Ordering::SeqCst) {
                            entries.push(json!({"rev":"r9","size":3,"server_modified":"2026-01-09T00:00:00Z"}));
                        }
                        Json(json!({"is_deleted":false,"has_more":false,"entries":entries}))
                    }
                }),
            )
            .route(
                "/files/get_metadata",
                post(move |Json(request): Json<Value>| {
                    let restored = restored.clone();
                    async move {
                        let done = restored.load(std::sync::atomic::Ordering::SeqCst);
                        match request["path"].as_str().unwrap_or("") {
                            "/f.txt" if done => (StatusCode::OK, Json(file("r9", 3, "id:F"))),
                            "/f.txt" => (StatusCode::OK, Json(file("r3", 7, "id:F"))),
                            "rev:r1" => (StatusCode::OK, Json(file("r1", 3, "id:F"))),
                            "rev:o1" => (StatusCode::OK, Json(file("o1", 3, "id:OTHER"))),
                            _ => (
                                StatusCode::CONFLICT,
                                Json(json!({"error_summary":"path/not_found/","error":{".tag":"path"}})),
                            ),
                        }
                    }
                }),
            )
            .route(
                "/files/restore",
                post(move |Json(request): Json<Value>| {
                    let (seen, made) = (seen.clone(), made.clone());
                    async move {
                        seen.lock().unwrap().push(request["rev"].as_str().unwrap_or("").to_string());
                        made.store(true, std::sync::atomic::Ordering::SeqCst);
                        Json(json!({".tag":"file","name":"f.txt","path_display":"/f.txt","rev":"r9","size":3}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let foreign = provider.restore_version("/f.txt", "o1").await;
        let unknown = provider.restore_version("/f.txt", "r0").await;
        assert_eq!(*restores.lock().unwrap(), Vec::<String>::new());
        let outside = provider.restore_version("/f.txt", "r1").await;
        server.abort();
        for refused in [&foreign, &unknown] {
            assert!(
                matches!(refused, Err(ProviderError::NotFound(m)) if m.contains("list its versions again")),
                "{refused:?}"
            );
        }
        assert!(outside.is_ok(), "{outside:?}");
        assert_eq!(*restores.lock().unwrap(), ["r1"]);
    }

    /// A files/restore that was sent and not refused is applied as far as
    /// a retry goes: an answer that names no revision, or none in time, is
    /// an applied, unconfirmed restore, sent once.
    #[tokio::test]
    async fn a_dropbox_restore_without_its_receipt_is_applied_once() {
        use axum::{routing::post, Json, Router};
        use serde_json::{json, Value};
        let restores: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let seen = restores.clone();
        let app = Router::new()
            .route(
                "/files/list_revisions",
                post(|| async {
                    Json(json!({"is_deleted":false,"has_more":false,"entries":[
                        {"rev":"r2","size":5,"server_modified":"2026-01-02T00:00:00Z"},
                        {"rev":"r1","size":3,"server_modified":"2026-01-01T00:00:00Z"}
                    ]}))
                }),
            )
            .route(
                "/files/get_metadata",
                post(|Json(request): Json<Value>| async move {
                    let path = request["path"].as_str().unwrap_or("").to_string();
                    Json(
                        json!({".tag":"file","name":"f.txt","path_lower":path,"path_display":path,
                        "id":"id:F","rev":"r2","size":5,"server_modified":"2026-01-02T00:00:00Z"}),
                    )
                }),
            )
            .route(
                "/files/restore",
                post(move |Json(request): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        let path = request["path"].as_str().unwrap_or("").to_string();
                        seen.lock().unwrap().push(path.clone());
                        if path == "/slow.txt" {
                            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        }
                        Json(json!({".tag":"file","name":"f.txt","size":3}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        provider.client = reqwest::Client::builder()
            .read_timeout(std::time::Duration::from_millis(500))
            .build()
            .unwrap();
        for path in ["/norev.txt", "/slow.txt"] {
            let outcome = provider.restore_version(path, "r1").await;
            assert!(
                outcome.as_ref().is_err_and(crate::providers::was_applied),
                "{path}: {outcome:?}"
            );
        }
        server.abort();
        assert_eq!(*restores.lock().unwrap(), ["/norev.txt", "/slow.txt"]);
    }

    #[tokio::test]
    async fn ehud_trash_recovers_from_throttle_without_repeating_completed_probes() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::{json, Value};
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = Router::new()
            .route(
                "/files/list_folder",
                post(|| async {
                    Json(json!({"entries":[
                    {".tag":"deleted","name":"first","path_display":"/first"},
                    {".tag":"deleted","name":"busy","path_display":"/busy"}
                ],"cursor":"done","has_more":false}))
                }),
            )
            .route(
                "/files/list_revisions",
                post(move |Json(request): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        let path = request["path"].as_str().unwrap().to_owned();
                        let mut calls = seen.lock().unwrap();
                        let throttle = path == "/busy" && !calls.contains(&path);
                        calls.push(path);
                        if throttle {
                            (
                                StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({"error":{".tag":"too_many_requests"},"retry_after":0})),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({"is_deleted":true,"has_more":false,
                            "entries":[{"rev":"good","size":7,"is_restorable":true}]})),
                            )
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        let rows = provider.list_deleted("/").await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|row| row.metadata.get("trash_kind").map(String::as_str) == Some("file")));
        assert_eq!(*calls.lock().unwrap(), ["/first", "/busy", "/busy"]);
        server.abort();
    }

    /// Local Dropbox fixture for the trash throttle tests: `list_folder` lists
    /// `rows` as deleted entries, and `throttled(endpoint, path, attempt)`
    /// decides which calls answer 429 with `body`. Every call is recorded as
    /// `endpoint path`.
    async fn trash_fixture(
        rows: &'static [&'static str],
        throttle_body: serde_json::Value,
        throttled: fn(&str, &str, usize) -> bool,
    ) -> (
        DropboxProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{extract::Path, http::StatusCode, routing::post, Json, Router};
        use serde_json::{json, Value};
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let app = Router::new()
            .route(
                "/files/list_folder",
                post(move || async move {
                    let entries: Vec<Value> = rows
                        .iter()
                        .map(|row| json!({".tag":"deleted","name":row,"path_display":format!("/{row}")}))
                        .collect();
                    Json(json!({"entries":entries,"cursor":"done","has_more":false}))
                }),
            )
            .route(
                "/files/{endpoint}",
                post(move |Path(endpoint): Path<String>, Json(request): Json<Value>| {
                    let seen = seen.clone();
                    let throttle_body = throttle_body.clone();
                    async move {
                        let path = request["path"].as_str().unwrap().to_owned();
                        let call = format!("{endpoint} {path}");
                        let attempt = {
                            let mut calls = seen.lock().unwrap();
                            calls.push(call.clone());
                            calls.iter().filter(|c| **c == call).count()
                        };
                        if throttled(&endpoint, &path, attempt) {
                            return (StatusCode::TOO_MANY_REQUESTS, Json(throttle_body));
                        }
                        match endpoint.as_str() {
                            "list_revisions" => (
                                StatusCode::OK,
                                Json(json!({"is_deleted":true,"has_more":false,
                                    "entries":[{"rev":"good","size":7,"is_restorable":true}]})),
                            ),
                            "restore" => (StatusCode::OK, Json(json!({"rev":"good"}))),
                            other => panic!("unexpected endpoint {other}"),
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut provider = fixture_connected();
        provider.content_base_override = Some(format!("http://{addr}"));
        (provider, calls, server)
    }

    // #960 review low 3: restoring right after a large listing is when Dropbox
    // throttles, and neither the revision lookup nor files/restore retried.
    #[tokio::test]
    async fn ehud_restore_retries_a_throttled_lookup_and_restore_call() {
        let (mut provider, calls, server) = trash_fixture(
            &["file.txt"],
            serde_json::json!({"error":{".tag":"too_many_requests"},"retry_after":0}),
            |_, _, attempt| attempt == 1,
        )
        .await;
        provider
            .restore_file("/file.txt", "")
            .await
            .expect("a throttled restore is retried like the listing");
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "list_revisions /file.txt",
                "list_revisions /file.txt",
                "restore /file.txt",
                "restore /file.txt",
            ]
        );
        server.abort();
    }

    // Pre-existing, found by the #960 review: Dropbox nests `retry_after`
    // under `error`, so the body hint was never read and a zero-second hint
    // fell back to the 1 s default, past a spent budget.
    #[tokio::test]
    async fn ehud_trash_retry_reads_the_hint_nested_under_error() {
        let (mut provider, calls, server) = trash_fixture(
            &["busy"],
            serde_json::json!({"error_summary":"too_many_requests/..",
                "error":{"reason":{".tag":"too_many_requests"},"retry_after":0}}),
            |_, _, attempt| attempt == 1,
        )
        .await;
        provider.trash_throttle_budget = Some(std::time::Duration::ZERO);
        let rows = provider
            .list_deleted("/")
            .await
            .expect("a zero-second hint fits an empty budget");
        assert_eq!(rows[0].metadata["trash_kind"], "file");
        assert_eq!(
            *calls.lock().unwrap(),
            ["list_revisions /busy", "list_revisions /busy"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ehud_trash_gives_up_after_two_retries() {
        let (mut provider, calls, server) = trash_fixture(
            &["busy"],
            serde_json::json!({"error":{".tag":"too_many_requests"},"retry_after":0}),
            |_, _, _| true,
        )
        .await;
        let err = provider
            .list_deleted("/")
            .await
            .expect_err("a persistent throttle stays an error");
        assert!(err.to_string().contains("throttled"), "{err}");
        assert_eq!(calls.lock().unwrap().len(), 3, "one call and two retries");
        server.abort();
    }

    // Live retest for #397: the reporter saw a 409 restoring from the Dropbox
    // trash, and folders rendered with the file icon. Both come from the same
    // place: a Dropbox tombstone does not carry the entry kind, so the listing
    // was guessing it and the restore used the latest revision even when it was
    // not restorable.
    //
    // This is the red/green proof on a live account. On a pre-#738 build the
    // listing labels the trashed folder as a file and the restore of an expired
    // revision answers 409; with the revision probe it passes.
    //
    // Run explicitly (never in CI):
    //   cargo test --release --lib live_trash_identifies_kinds_and_restores -- --ignored --nocapture
    // Env: DROPBOX_TEST_PROFILE (default "My Dropbox").
    //
    // The test builds its own uniquely named tree, trashes a file and a folder,
    // reads the trash, restores the file and byte-compares it, checks that the
    // folder restore is refused with the explanation rather than a raw 409, and
    // removes what it created. It never empties the trash: that is the whole
    // account's, not this test's.
    #[tokio::test]
    #[ignore = "live Dropbox test; run explicitly"]
    async fn live_trash_identifies_kinds_and_restores_a_file() {
        let profile_query =
            std::env::var("DROPBOX_TEST_PROFILE").unwrap_or_else(|_| "My Dropbox".to_string());
        let status = crate::credential_store::CredentialStore::init().expect("vault init failed");
        if status == "MASTER_PASSWORD_REQUIRED" {
            let password = zeroize::Zeroizing::new(
                std::env::var("AEROFTP_MASTER_PASSWORD")
                    .expect("set AEROFTP_MASTER_PASSWORD for this master-mode test vault"),
            );
            crate::credential_store::CredentialStore::unlock_with_master(&password, None)
                .expect("test vault unlock failed");
        }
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
            .unwrap_or_else(|| panic!("test profile {profile_query:?} not found"));
        let profile_id = matched
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        // Same two steps the CLI takes for an OAuth profile: the app keys come
        // from the vault's oauth client config, the refresh chain is bound by
        // profile id, and connect() resolves the access token from it.
        let (app_key, app_secret) =
            crate::bridge_commands::resolve_oauth_client_config(&store, "dropbox");
        let mut p = DropboxProvider::new(DropboxConfig::new(&app_key, &app_secret))
            .with_profile_id(&profile_id);
        p.connect().await.expect("connect failed");

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let root = format!("/aeroftp-397-live-{stamp}");
        let body = format!("aeroftp 397 live retest\nstamp {stamp}\n");
        // The local fixture lives in a directory the OS creates for this run,
        // not under a predictable name in the shared temp dir: a path another
        // local user could create first, as a symlink for instance, would turn
        // this write into an overwrite of whatever the link points at.
        let scratch = tempfile::tempdir().expect("private scratch dir");
        let local = scratch.path().join("upload.txt");
        let back = scratch.path().join("restored.txt");
        tokio::fs::write(&local, body.as_bytes())
            .await
            .expect("write local fixture");

        // Every remote step runs inside this block and reports instead of
        // panicking. Once the first mkdir succeeds, a panic anywhere skips the
        // cleanup below and leaves the tree on a real account, and the setup
        // steps fail as easily as the listing does: they were the exits the
        // previous version still left open. What the checks need is captured
        // here and asserted only after the cleanup has run.
        let observed: Result<(_, _, _, _), String> = async {
            p.mkdir(&root)
                .await
                .map_err(|e| format!("mkdir root: {e}"))?;
            p.mkdir(&format!("{root}/sub"))
                .await
                .map_err(|e| format!("mkdir sub: {e}"))?;
            p.upload(local.to_str().unwrap(), &format!("{root}/file.txt"), None)
                .await
                .map_err(|e| format!("upload file: {e}"))?;
            p.upload(
                local.to_str().unwrap(),
                &format!("{root}/sub/nested.txt"),
                None,
            )
            .await
            .map_err(|e| format!("upload nested: {e}"))?;

            // Trash both kinds, then read the trash back.
            p.delete(&format!("{root}/file.txt"))
                .await
                .map_err(|e| format!("delete file: {e}"))?;
            p.delete(&format!("{root}/sub"))
                .await
                .map_err(|e| format!("delete sub: {e}"))?;
            let deleted = p
                .list_deleted(&root)
                .await
                .map_err(|e| format!("list_deleted: {e}"))?;

            // The file must come back byte for byte. The stale rev is passed on
            // purpose: passing means the tombstone was revalidated rather than
            // trusted.
            let restore_outcome = p
                .restore_file(&format!("{root}/file.txt"), "stale-rev")
                .await;
            let restored_bytes = if restore_outcome.is_ok() {
                p.download(&format!("{root}/file.txt"), back.to_str().unwrap(), None)
                    .await
                    .ok();
                tokio::fs::read(&back).await.ok()
            } else {
                None
            };
            let folder_restore = p.restore_file(&format!("{root}/sub"), "").await;
            Ok((deleted, restore_outcome, restored_bytes, folder_restore))
        }
        .await;

        // Clean up first, whatever happened above, so a failure cannot litter
        // the account. The local fixture goes with `scratch` when it drops.
        p.delete(&format!("{root}/file.txt")).await.ok();
        let cleanup = p.delete(&root).await;
        let still_there = p.exists(&root).await.unwrap_or(false);

        let (deleted, restore_outcome, restored_bytes, folder_restore) =
            observed.unwrap_or_else(|e| {
                panic!("live #397 retest failed before its checks (cleanup already ran): {e}")
            });

        // A row that is not in the listing at all and a row whose kind was not
        // established have to stay distinguishable: Dropbox's trash listing is
        // eventually consistent, so a missing row means "ask again", while an
        // empty kind means the probe answered and could not name it. Collapsing
        // them into one empty string would report the first as the second.
        let row = |name: &str| deleted.iter().find(|e| e.name == name);
        let kind = |name: &str| -> String {
            row(name)
                .and_then(|e| e.metadata.get("trash_kind").cloned())
                .unwrap_or_default()
        };
        let folder_listed = row("sub").is_some();
        let file_listed = row("file.txt").is_some();
        let folder_kind = kind("sub");
        let file_kind = kind("file.txt");
        let file_rev = row("file.txt")
            .and_then(|e| e.metadata.get("rev"))
            .cloned()
            .unwrap_or_default();

        // The two halves of the report: the folder must not read as a file, and
        // the file must carry a revision the restore can actually use.
        assert!(
            folder_listed && file_listed,
            "the trash listing did not carry both rows back: {deleted:#?}"
        );
        assert_eq!(
            folder_kind, "folder",
            "trashed folder read as {folder_kind:?}"
        );
        assert_eq!(file_kind, "file");
        assert!(
            !file_rev.is_empty(),
            "no usable revision on the trashed file"
        );
        restore_outcome.expect("restore file");
        assert_eq!(
            restored_bytes.as_deref(),
            Some(body.as_bytes()),
            "restored file differs from what was uploaded"
        );
        // Dropbox restores file revisions and has no folder equivalent, so the
        // 409 the reporter saw is the API being asked something it cannot do.
        // What matters is that the message says so instead of the status code.
        let err = folder_restore
            .expect_err("a folder restore cannot succeed on Dropbox")
            .to_string();
        assert!(
            err.contains("dropbox.com") && !err.contains("409"),
            "folder restore should explain itself, got: {err}"
        );
        cleanup.expect("cleanup root");
        assert!(!still_there, "test tree still present at {root}");
        eprintln!("live #397 retest passed against profile {profile_query:?}, tree {root} removed");
    }

    #[test]
    fn clone_for_transfer_requires_connection() {
        let p = DropboxProvider::new(demo_cfg());
        assert!(!p.is_connected());
        assert!(matches!(
            p.clone_for_transfer(),
            Err(ProviderError::NotConnected)
        ));
    }

    #[test]
    fn connected_clone_succeeds_and_reports_same_provider_type() {
        let p = fixture_connected();
        let worker = p.clone_for_transfer().expect("connected clone");
        assert_eq!(worker.provider_type(), ProviderType::Dropbox);
        assert!(worker.is_connected());
        assert_eq!(
            p.transfer_executor_kind(),
            ProviderTransferExecutorKind::HttpClonePool
        );
        assert_eq!(p.transfer_executor_max_sessions(), 4);
    }

    #[test]
    fn clone_and_primary_are_distinct_objects() {
        let p = fixture_connected();
        let worker = p.clone_for_transfer().expect("clone");
        let primary_ptr = &p as *const _ as usize;
        let worker_ptr = worker.as_ref() as *const dyn StorageProvider as *const () as usize;
        assert_ne!(primary_ptr, worker_ptr);
        assert_eq!(worker.provider_type(), ProviderType::Dropbox);
    }

    #[test]
    fn clone_shares_oauth_refresh_guard() {
        let p = fixture_connected();
        let worker = p.clone();
        // OAuth2Manager::clone shares Arc refresh_guard; prove via primary
        // clone of the manager fields through another clone path.
        assert!(std::sync::Arc::ptr_eq(
            &p.oauth_manager.refresh_guard_for_test(),
            &worker.oauth_manager.refresh_guard_for_test()
        ));
    }

    #[test]
    fn runtime_composition_yields_http_clone_pool_when_connected() {
        use crate::provider_transfer_executor::{
            compose_runtime_transfer_capabilities, resolve_session_model,
        };
        use crate::transfer_dag::Capability;

        let p = fixture_connected();
        let advertised = p.transfer_capabilities();
        let can_clone = p.clone_for_transfer().is_ok();
        assert!(can_clone);
        let caps = compose_runtime_transfer_capabilities(
            &advertised,
            p.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Supported);
        assert_eq!(caps.session_pool, Capability::Supported);
        assert_eq!(caps.max_file_slots, Some(4));
        assert_eq!(caps.max_chunk_slots, Some(4));

        let model = resolve_session_model(
            ProviderType::Dropbox,
            &caps,
            p.transfer_executor_kind(),
            can_clone,
            p.transfer_executor_max_sessions(),
            8,
        );
        assert!(matches!(
            model,
            crate::provider_transfer_executor::ProviderExecutorSessionModel::HttpClonePool { .. }
        ));
        assert_eq!(model.max_leases(), 4);
    }

    #[test]
    fn forced_clone_failure_demotes_runtime_file_parallelism() {
        use crate::provider_transfer_executor::compose_runtime_transfer_capabilities;
        use crate::transfer_dag::Capability;

        let p = DropboxProvider::new(demo_cfg());
        assert_eq!(
            p.transfer_executor_kind(),
            ProviderTransferExecutorKind::HttpClonePool
        );
        let can_clone = p.clone_for_transfer().is_ok();
        assert!(!can_clone);
        let caps = compose_runtime_transfer_capabilities(
            &p.transfer_capabilities(),
            p.transfer_executor_kind(),
            can_clone,
        );
        assert_eq!(caps.file_parallel, Capability::Unsupported);
        assert_eq!(caps.session_pool, Capability::Unsupported);
        assert_eq!(caps.max_file_slots, Some(1));
        assert_eq!(caps.max_chunk_slots, Some(4));
    }

    #[tokio::test]
    async fn concurrent_append_puts_overlap_on_independent_workers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        use axum::{extract::Request, http::StatusCode, routing::post, Router};

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let request_count = Arc::new(AtomicUsize::new(0));
        let offsets = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        // Barrier-backed peak: all four part workers must arrive before any
        // response completes, so peak is exact (not sleep-timing dependent).
        let gate = Arc::new(tokio::sync::Barrier::new(4));
        let in_flight_h = Arc::clone(&in_flight);
        let peak_h = Arc::clone(&peak);
        let count_h = Arc::clone(&request_count);
        let offsets_h = Arc::clone(&offsets);
        let gate_h = Arc::clone(&gate);

        let app = Router::new().route(
            "/files/upload_session/append_v2",
            post(move |req: Request| {
                let in_flight = Arc::clone(&in_flight_h);
                let peak = Arc::clone(&peak_h);
                let count = Arc::clone(&count_h);
                let offsets = Arc::clone(&offsets_h);
                let gate = Arc::clone(&gate_h);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let arg = req
                        .headers()
                        .get("Dropbox-API-Arg")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let parsed: serde_json::Value =
                        serde_json::from_str(&arg).unwrap_or(serde_json::json!({}));
                    let offset = parsed
                        .pointer("/cursor/offset")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(u64::MAX);
                    let close = parsed
                        .get("close")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    assert!(!close, "part workers must never set close=true");
                    offsets.lock().unwrap().push(offset);

                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    gate.wait().await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    let _ = axum::body::to_bytes(req.into_body(), 1024 * 1024).await;
                    StatusCode::OK
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let mut primary = fixture_connected();
        primary.content_base_override = Some(format!("http://{addr}"));
        let meta = DropboxMultipartMeta {
            session_id: "sess-concurrent".to_string(),
            total: 4 * 1024,
            part: 1024,
            path: "/f.bin".to_string(),
            client_modified: None,
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".to_string(),
        };

        let mut workers: Vec<Box<dyn StorageProvider>> = (0..4)
            .map(|_| primary.clone_for_transfer().expect("worker clone"))
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for (i, mut worker) in workers.drain(..).enumerate() {
            let handle = handle.clone();
            let part = (i as u32) + 1;
            set.spawn(async move {
                worker
                    .upload_part(&handle, part, vec![b'y'; 64])
                    .await
                    .map_err(|e| e.to_string())
            });
        }
        let mut receipts = Vec::new();
        while let Some(res) = set.join_next().await {
            receipts.push(res.expect("join").expect("upload_part"));
        }
        receipts.sort_by_key(|r| r.part_number);
        assert_eq!(receipts.len(), 4);
        for (i, r) in receipts.iter().enumerate() {
            assert_eq!(r.part_number, (i as u32) + 1);
        }

        let mut seen = offsets.lock().unwrap().clone();
        seen.sort();
        assert_eq!(seen, vec![0, 1024, 2048, 3072]);

        let observed_peak = peak.load(Ordering::SeqCst);
        assert_eq!(request_count.load(Ordering::SeqCst), 4);
        assert_eq!(
            observed_peak, 4,
            "barrier-backed fixture must record exact peak=4 (got {observed_peak})"
        );

        server.abort();
    }

    #[tokio::test]
    async fn out_of_order_append_returns_requested_part_numbers() {
        use axum::{extract::Request, http::StatusCode, routing::post, Router};

        let app = Router::new().route(
            "/files/upload_session/append_v2",
            post(|req: Request| async move {
                let arg = req
                    .headers()
                    .get("Dropbox-API-Arg")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let parsed: serde_json::Value =
                    serde_json::from_str(&arg).unwrap_or(serde_json::json!({}));
                let offset = parsed
                    .pointer("/cursor/offset")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                // Higher offsets complete first so completion order differs
                // from part number order.
                let delay_ms = 20u64 * (4u64.saturating_sub(offset / 1024));
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                let _ = axum::body::to_bytes(req.into_body(), 64 * 1024).await;
                StatusCode::OK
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
        primary.content_base_override = Some(format!("http://{addr}"));
        let meta = DropboxMultipartMeta {
            session_id: "sess-ooo".to_string(),
            total: 4096,
            part: 1024,
            path: "/f.bin".to_string(),
            client_modified: None,
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".into(),
        };
        let mut set = tokio::task::JoinSet::new();
        for part in [4u32, 1, 3, 2] {
            let mut worker = primary.clone_for_transfer().expect("clone");
            let handle = handle.clone();
            set.spawn(async move {
                worker
                    .upload_part(&handle, part, vec![0u8; 32])
                    .await
                    .map(|r| (part, r))
                    .map_err(|e| e.to_string())
            });
        }
        let mut got = Vec::new();
        while let Some(res) = set.join_next().await {
            let (requested, receipt) = res.unwrap().unwrap();
            assert_eq!(receipt.part_number, requested);
            got.push(receipt.part_number);
        }
        got.sort();
        assert_eq!(got, vec![1, 2, 3, 4]);
        server.abort();
    }

    #[tokio::test]
    async fn concurrent_session_lifecycle_start_close_finish_contract() {
        use std::sync::{Arc, Mutex};

        use axum::{body::Bytes, extract::Request, http::StatusCode, routing::post, Router};

        #[derive(Default, Clone)]
        struct Record {
            path: String,
            body_len: usize,
            arg: String,
        }
        let records = Arc::new(Mutex::new(Vec::<Record>::new()));
        let records_h = Arc::clone(&records);

        let app = Router::new()
            .route(
                "/files/upload_session/start",
                post({
                    let records = Arc::clone(&records_h);
                    move |req: Request| {
                        let records = Arc::clone(&records);
                        async move {
                            let arg = req
                                .headers()
                                .get("Dropbox-API-Arg")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            let body = axum::body::to_bytes(req.into_body(), 64 * 1024)
                                .await
                                .unwrap_or_else(|_| Bytes::new());
                            records.lock().unwrap().push(Record {
                                path: "start".into(),
                                body_len: body.len(),
                                arg,
                            });
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({
                                    "session_id": "sess-lifecycle"
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/files/upload_session/append_v2",
                post({
                    let records = Arc::clone(&records_h);
                    move |req: Request| {
                        let records = Arc::clone(&records);
                        async move {
                            let arg = req
                                .headers()
                                .get("Dropbox-API-Arg")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            let body = axum::body::to_bytes(req.into_body(), 64 * 1024)
                                .await
                                .unwrap_or_else(|_| Bytes::new());
                            records.lock().unwrap().push(Record {
                                path: "append".into(),
                                body_len: body.len(),
                                arg,
                            });
                            StatusCode::OK
                        }
                    }
                }),
            )
            .route(
                "/files/upload_session/finish",
                post({
                    let records = Arc::clone(&records_h);
                    move |req: Request| {
                        let records = Arc::clone(&records);
                        async move {
                            let arg = req
                                .headers()
                                .get("Dropbox-API-Arg")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            let body = axum::body::to_bytes(req.into_body(), 64 * 1024)
                                .await
                                .unwrap_or_else(|_| Bytes::new());
                            records.lock().unwrap().push(Record {
                                path: "finish".into(),
                                body_len: body.len(),
                                arg,
                            });
                            StatusCode::OK
                        }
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
        primary.content_base_override = Some(format!("http://{addr}"));

        // begin encodes runner part size = DROPBOX_MULTIPART_PART_SIZE (8 MiB).
        // Two parts ⇒ total just over one full part.
        let total = DROPBOX_MULTIPART_PART_SIZE + 1024;
        let handle = primary
            .begin_multipart_upload("/aeroftp-test/life.bin", total, None, None)
            .await
            .expect("begin");
        let meta = DropboxMultipartMeta::decode(&handle.upload_id).expect("meta");
        assert_eq!(meta.session_id, "sess-lifecycle");
        assert_eq!(meta.part, DROPBOX_MULTIPART_PART_SIZE);
        assert_eq!(meta.total, total);

        // Parts on workers (must not close/finish).
        let mut w1 = primary.clone_for_transfer().unwrap();
        let mut w2 = primary.clone_for_transfer().unwrap();
        w1.upload_part(&handle, 1, vec![1u8; 32])
            .await
            .expect("part1");
        w2.upload_part(&handle, 2, vec![2u8; 32])
            .await
            .expect("part2");

        // Primary close + finish.
        primary
            .complete_multipart_upload(
                handle.clone(),
                vec![
                    UploadedPart {
                        part_number: 1,
                        etag: String::new(),
                    },
                    UploadedPart {
                        part_number: 2,
                        etag: String::new(),
                    },
                ],
            )
            .await
            .expect("complete");

        // Documented no-op abort.
        primary
            .abort_multipart_upload(handle)
            .await
            .expect("abort no-op");

        let recs = records.lock().unwrap().clone();
        let starts: Vec<_> = recs.iter().filter(|r| r.path == "start").collect();
        let finishes: Vec<_> = recs.iter().filter(|r| r.path == "finish").collect();
        let appends: Vec<_> = recs.iter().filter(|r| r.path == "append").collect();
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].body_len, 0, "start body must be empty");
        let start_arg: serde_json::Value = serde_json::from_str(&starts[0].arg).unwrap();
        assert_eq!(
            start_arg
                .pointer("/session_type/.tag")
                .and_then(|v| v.as_str()),
            Some("concurrent")
        );
        assert_eq!(
            start_arg.get("close").and_then(|v| v.as_bool()),
            Some(false)
        );

        // Two part appends (close=false) + one close=true from primary.
        assert_eq!(appends.len(), 3);
        let part_appends: Vec<_> = appends
            .iter()
            .filter(|r| {
                let a: serde_json::Value = serde_json::from_str(&r.arg).unwrap();
                a.get("close").and_then(|v| v.as_bool()) == Some(false)
            })
            .collect();
        let close_appends: Vec<_> = appends
            .iter()
            .filter(|r| {
                let a: serde_json::Value = serde_json::from_str(&r.arg).unwrap();
                a.get("close").and_then(|v| v.as_bool()) == Some(true)
            })
            .collect();
        assert_eq!(part_appends.len(), 2);
        assert_eq!(close_appends.len(), 1);
        assert_eq!(close_appends[0].body_len, 0);
        let close_arg: serde_json::Value = serde_json::from_str(&close_appends[0].arg).unwrap();
        assert_eq!(
            close_arg.pointer("/cursor/offset").and_then(|v| v.as_u64()),
            Some(total)
        );

        assert_eq!(finishes.len(), 1);
        assert_eq!(finishes[0].body_len, 0, "finish body must be empty");

        // Order: start, two parts (any order), close, finish.
        let paths: Vec<&str> = recs.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths.first().copied(), Some("start"));
        assert_eq!(paths.last().copied(), Some("finish"));
        let close_idx = paths.iter().rposition(|p| *p == "append").unwrap();
        // The last append is close=true (after both part appends).
        let last_append_arg: serde_json::Value =
            serde_json::from_str(&recs[close_idx].arg).unwrap();
        assert_eq!(
            last_append_arg.get("close").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert!(close_idx < paths.len() - 1);

        server.abort();
    }

    #[test]
    fn clone_multipart_worker_helper_returns_some_only_when_connected() {
        use crate::transfer_multipart::clone_multipart_worker;

        let disconnected = DropboxProvider::new(demo_cfg());
        assert!(clone_multipart_worker(&disconnected).is_none());

        let connected = fixture_connected();
        assert!(clone_multipart_worker(&connected).is_some());
    }

    #[tokio::test]
    async fn one_part_failure_leaves_sibling_worker_usable() {
        use axum::{extract::Request, http::StatusCode, routing::post, Router};

        let app = Router::new().route(
            "/files/upload_session/append_v2",
            post(|req: Request| async move {
                let arg = req
                    .headers()
                    .get("Dropbox-API-Arg")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let parsed: serde_json::Value =
                    serde_json::from_str(&arg).unwrap_or(serde_json::json!({}));
                let offset = parsed
                    .pointer("/cursor/offset")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let _ = axum::body::to_bytes(req.into_body(), 64 * 1024).await;
                if offset == 1024 {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    StatusCode::OK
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
        primary.content_base_override = Some(format!("http://{addr}"));
        let meta = DropboxMultipartMeta {
            session_id: "sess-fail".to_string(),
            total: 2048,
            part: 1024,
            path: "/f.bin".to_string(),
            client_modified: None,
        };
        let handle = MultipartHandle {
            upload_id: meta.encode(),
            remote_path: "/f.bin".into(),
        };
        let mut w1 = primary.clone_for_transfer().unwrap();
        let mut w2 = primary.clone_for_transfer().unwrap();
        let ok = w1.upload_part(&handle, 1, vec![1u8; 8]).await;
        let err = w2.upload_part(&handle, 2, vec![2u8; 8]).await;
        assert!(ok.is_ok());
        assert!(err.is_err());
        assert!(primary.is_connected());
        server.abort();
    }

    /// Dropbox leaves the order of `list_revisions` unspecified; the
    /// versions dialog reads row 0 as the current revision.
    #[test]
    fn dropbox_revisions_come_back_current_first_then_newest_first() {
        let body = r#"{"is_deleted":false,"entries":[
            {"rev":"a2","size":12,"server_modified":"2026-11-16T15:01:00Z"},
            {"rev":"a1","size":8,"server_modified":"2026-11-16T15:00:00Z"},
            {"rev":"a3","size":16,"server_modified":"2026-11-16T15:02:00Z"}
        ]}"#;
        let current = |rev: &str| {
            Some(crate::providers::FileVersion {
                id: rev.to_string(),
                modified: Some("2026-11-16T15:03:00Z".to_string()),
                size: 20,
                modified_by: None,
                deleted: false,
            })
        };
        let versions = super::revisions_in_dialog_order(body, current("a3")).expect("parse");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["a3", "a2", "a1"]);
        assert_eq!(versions[0].size, 16, "the listed row, not the metadata");
        // The current revision is told by the file's rev, not by its time.
        let versions = super::revisions_in_dialog_order(body, current("a2")).expect("parse");
        assert_eq!(versions[0].id, "a2");
        // a4 was uploaded after the listing: row 0 is a4 from the metadata,
        // and a3 stays below it with its Restore.
        let versions = super::revisions_in_dialog_order(body, current("a4")).expect("parse");
        let ids: Vec<&str> = versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["a4", "a3", "a2", "a1"]);
        assert_eq!(versions[0].size, 20);
    }

    /// A Stop pressed before the request is ready sends no write;
    /// without one the same copy is sent.
    #[tokio::test]
    async fn a_stop_during_the_lookup_sends_no_copy() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let (base, seen) = fixture::serve(|_, _| fixture::reply(200, "{}")).await;
        let mut provider = test_provider();
        provider.connected = true;
        provider.content_base_override = Some(base);
        provider.test_access_token = Some("t".into());
        stoppable(seen.as_ref(), provider.server_side_copy("/a", "/b"))
            .await
            .expect("copy");
        assert_eq!(seen.count("copy_v2"), 1);
        seen.press_stop();
        let outcome = stoppable(seen.as_ref(), provider.server_side_copy("/a", "/b")).await;
        assert!(
            matches!(outcome, Err(ProviderError::Cancelled)),
            "{outcome:?}"
        );
        assert_eq!(seen.count("copy_v2"), 1);
    }
}
