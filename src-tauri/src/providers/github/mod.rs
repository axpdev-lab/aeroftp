//! GitHub Storage Provider
//!
//! Dual-mode GitHub integration:
//! - **Repo mode** (default): Browse repository contents via the Contents/Trees API,
//!   upload/download files, manage branches.
//! - **Releases mode**: Browse releases as directories, download/upload release assets.
//!
//! Authentication uses a GitHub Personal Access Token (classic or fine-grained).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

pub(crate) mod actions;
pub mod auth;
mod client;
mod errors;
mod graphql;
mod model;
pub(crate) mod pages;
mod rate_limit;
mod releases_mode;
mod repo_mode;

pub use self::model::*;

use self::client::GitHubHttpClient;
use self::errors::GitHubError;
use self::releases_mode::{
    asset_to_entry, create_release, delete_release, delete_release_asset, download_release_asset,
    get_release_info, list_release_assets, list_releases, release_to_entry, upload_release_asset,
    CreateReleaseParams, VIRTUAL_RELEASES_DIR,
};
use crate::providers::HttpResultExt;

use super::{
    commit_message, ProviderConfig, ProviderError, ProviderType, RemoteEntry, ShareLinkOptions,
    ShareLinkResult, StorageProvider,
};
use async_trait::async_trait;
use secrecy::SecretString;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
enum GitHubVirtualPath {
    ReleasesRoot,
    ReleaseTag(String),
    ReleaseAsset { tag: String, asset_name: String },
}

/// Write-mode policy detected during connect.
#[derive(Debug, Clone, PartialEq)]
pub enum GitHubWriteMode {
    /// Not yet determined (pre-connect).
    Unknown,
    /// User has push access and branch is not protected: direct commits allowed.
    DirectWrite,
    /// Branch is protected but user/app has bypass: direct commits allowed.
    /// Falls back to BranchWorkflow if the first write is rejected; the
    /// fallback reads the base's tip then, not at connect (S3b).
    DirectWriteProtected {},
    /// Branch is protected; provider will auto-create a working branch.
    BranchWorkflow { branch: String },
    /// Token only has read access.
    ReadOnly { reason: String },
}

/// Configuration for connecting to a GitHub repository.
#[derive(Debug, Clone)]
pub struct GitHubConfig {
    /// Personal access token.
    pub token: String,
    /// Repository owner (user or org).
    pub owner: String,
    /// Repository name.
    pub repo: String,
    /// Branch to browse (empty = default branch).
    pub branch: String,
    /// Initial path within the repo.
    pub initial_path: Option<String>,
}

impl GitHubConfig {
    /// Build a [`GitHubConfig`] from the generic [`ProviderConfig`].
    ///
    /// Expects:
    /// - `host`: `"owner/repo"` or `"github.com/owner/repo"`
    /// - `password`: the PAT
    /// - `extra["branch"]`: optional branch override
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let token = config
            .password
            .clone()
            .ok_or_else(|| ProviderError::InvalidConfig("GitHub token is required".into()))?;

        let host = config.host.trim().to_string();
        let path_part = host
            .strip_prefix("https://github.com/")
            .or_else(|| host.strip_prefix("github.com/"))
            .unwrap_or(&host);

        let parts: Vec<&str> = path_part.trim_matches('/').splitn(2, '/').collect();
        if parts.len() < 2 || parts[0].is_empty() || parts[1].is_empty() {
            return Err(ProviderError::InvalidConfig(
                "Host must be 'owner/repo' (e.g. 'octocat/Hello-World')".into(),
            ));
        }

        let (repo, host_branch) = match parts[1].rsplit_once('@') {
            Some((repo_name, branch_name)) if !repo_name.is_empty() && !branch_name.is_empty() => {
                (repo_name.to_string(), Some(branch_name.to_string()))
            }
            _ => (parts[1].to_string(), None),
        };

        let branch = config
            .extra
            .get("branch")
            .cloned()
            .or(host_branch)
            .unwrap_or_default();

        Ok(Self {
            token,
            owner: parts[0].to_string(),
            repo,
            branch,
            initial_path: config.initial_path.clone(),
        })
    }
}

/// How long a working branch's classification answers for the writes that
/// follow it, while they succeed (`refuse_stale_write`, S2 b). The price of
/// the bound: writes inside this window can land on a branch whose pull
/// request was merged inside it. Those commits stay on the working branch
/// (they are in no pull request yet), and the first write after the window
/// is refused: the merged pull request's head descends from the session's
/// anchor (`GitHubProvider::branch_anchor`), even though those writes moved
/// the tip past it (CodeRabbit review 5907590915).
const BRANCH_CHECK_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// How many working-branch names a walk tries (`name`, `name-2` ...).
const WORKING_BRANCH_CANDIDATES: u32 = 9;

/// What a working branch holds against its base
/// ([`GitHubProvider::classify_working_branch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkingBranchState {
    /// No such branch.
    Missing,
    /// Level with the base: nothing ahead, nothing behind (made at the
    /// base's tip, or fast-forwarded to it). Written as it is.
    NotAhead,
    /// Nothing ahead of the base, but behind it: merged with a merge commit,
    /// or left empty while the base moved on. Its tree is an older one of
    /// the base's. A refused write reuses it, fast-forwarded to the base
    /// first (R2, [`GitHubProvider::prepare_working_branch`]); a session
    /// already on it is poisoned at its next write instead
    /// ([`GitHubProvider::refuse_stale_write`]), since what it lists is that
    /// older tree (CodeRabbit 4573911759).
    Behind,
    /// Work the base does not hold yet.
    Pending,
    /// Squash- or rebase-merged, its tip the merged head: never written
    /// again (its commits are not in the base, so a write would revive
    /// them). This is the only kind of merged branch that is not reused.
    Merged,
}

/// Whether `error`, what a write request that was sent ended with, PROVES
/// the write did not happen (T4): a refusal the server itself sent for this
/// request. Everything else may have landed: a timeout (`timed_out_or` makes
/// it `ApiError { status: 408 }`, which a server's own 408 is treated as
/// too), a lost or unreadable answer, a 5xx, and every error produced
/// locally. The match has no catch-all: a variant added later does not
/// compile until it is placed here, and
/// `only_a_refusal_the_server_sent_disarms_the_poison` pins each one.
fn proves_not_written(error: &GitHubError) -> bool {
    match error {
        // What `classify_api_error` makes of a 4xx the server sent, and the
        // rate limits `execute` reads off the server's answer.
        GitHubError::Unauthorized
        | GitHubError::TokenExpired
        | GitHubError::InsufficientPermissions(_)
        | GitHubError::ProtectedBranch(_)
        | GitHubError::RequiredPullRequest
        | GitHubError::RepoNotFound
        | GitHubError::PathNotFound(_)
        | GitHubError::StaleObject { .. }
        | GitHubError::DuplicateAsset(_)
        | GitHubError::FileTooLarge { .. }
        | GitHubError::Unprocessable(_)
        | GitHubError::PrimaryRateLimit { .. }
        | GitHubError::SecondaryRateLimit { .. } => true,
        // A status the server sent, but not 408, which a local timeout
        // produces too.
        GitHubError::ApiError { status, .. } => (400..500).contains(status) && *status != 408,
        // Produced locally (before or after sending), a 5xx, a lost or
        // unreadable answer, or a GraphQL answer that does not say the
        // mutation was refused: the write may have landed.
        GitHubError::TargetChanged
        | GitHubError::PermissionDenied(_)
        | GitHubError::BranchNotFound(_)
        | GitHubError::NotFound(_)
        | GitHubError::ReleaseNotFound(_)
        | GitHubError::NetworkError(_)
        | GitHubError::ServerError(_)
        | GitHubError::PayloadTooLarge(_)
        | GitHubError::GraphQLError { .. }
        | GitHubError::ParseError(_)
        | GitHubError::InvalidInput(_) => false,
    }
}

/// Raises the session's poison when dropped, unless the write it guards was
/// refused by an answer (`refused`, only after [`proves_not_written`]): the
/// fallback write (S2 d, T4).
struct PoisonUnlessRefused(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);

impl PoisonUnlessRefused {
    fn refused(mut self) {
        self.0 = None;
    }
}

impl Drop for PoisonUnlessRefused {
    fn drop(&mut self) {
        if let Some(poison) = &self.0 {
            poison.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// GitHub storage provider implementing the [`StorageProvider`] trait.
///
/// Connects to a single repository and exposes its tree as a virtual filesystem.
pub struct GitHubProvider {
    client: GitHubHttpClient,
    owner: String,
    repo: String,
    branch: String,
    current_path: String,
    connected: bool,
    write_mode: GitHubWriteMode,
    /// `(branch, path) -> SHA`: used to supply the required `sha` on updates/deletes.
    sha_cache: HashMap<(String, String), String>,
    account_email: Option<String>,
    account_id: Option<u64>,
    account_name: Option<String>,
    /// The authenticated login (`GitHubUser.login`, `aeroftp[bot]` for an
    /// installation token): unique per account, unlike the display name in
    /// `account_name`. It names the account's working branch (P7).
    user_login: Option<String>,
    /// Repository size in bytes (converted from KB on connect).
    repo_size: Option<u64>,
    repo_id: Option<u64>,
    repo_private: bool,
    is_bot_token: bool,
    default_branch: String,
    /// Raised by the working-branch fallback; see
    /// `StorageProvider::target_poison`. Never lowered: a new connection is a
    /// new provider.
    poison: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the working branch was last classified as still writable
    /// (`refuse_stale_write`).
    last_branch_check: Option<std::time::Instant>,
    /// The working branch this session writes, anchored at its first check
    /// ([`WorkingBranchAnchor`]). Taken again for another branch; dropped
    /// when the session is poisoned.
    branch_anchor: Option<WorkingBranchAnchor>,
}

/// The working branch a session writes and its tip as the session's first
/// check of it read it, before the session's first write there
/// (`refuse_stale_write`). A pull request merged with a head that descends
/// from that tip was merged while the session was open
/// (`GitHubProvider::classify_working_branch`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkingBranchAnchor {
    branch: String,
    tip: String,
    /// Merged heads already compared with `tip` and found not to descend
    /// from it: merged before the session, or with no history in common
    /// with it (the comparison answered 404). That holds while the anchor
    /// stands, so each is compared once per session, not once per window.
    settled: std::collections::HashSet<String>,
    /// What the session's last completed check knew of the base's tip
    /// ([`AnchoredBase`]).
    base: AnchoredBase,
}

/// The base's tip as the session's last completed branch check saw it.
/// Every merge of a pull request moves the base, so a base still at that
/// tip says nothing was merged since, at no cost: the comparison with the
/// base already names it (`base_commit`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum AnchoredBase {
    /// No check of this anchor has completed yet.
    First,
    /// The tip at the last completed check.
    Known(String),
    /// A check completed with an answer that named no base tip.
    Unknown,
}

impl std::fmt::Debug for GitHubProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubProvider")
            .field("owner", &self.owner)
            .field("repo", &self.repo)
            .field("branch", &self.branch)
            .field("current_path", &self.current_path)
            .field("connected", &self.connected)
            .field("write_mode", &self.write_mode)
            .finish()
    }
}

impl GitHubProvider {
    /// Create a new provider from a parsed config.
    /// QA-GH-004: Returns Result: HTTP client construction can fail.
    pub fn new(config: GitHubConfig) -> Result<Self, ProviderError> {
        let token = SecretString::from(config.token);
        let current_path = Self::normalise_path(config.initial_path.as_deref().unwrap_or(""));
        let poison = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut client = GitHubHttpClient::new(token).map_err(ProviderError::from)?;
        client.poison = Some(poison.clone());
        Ok(Self {
            client,
            owner: config.owner,
            repo: config.repo,
            branch: config.branch,
            current_path,
            connected: false,
            write_mode: GitHubWriteMode::Unknown,
            sha_cache: HashMap::new(),
            account_email: None,
            account_id: None,
            account_name: None,
            user_login: None,
            repo_size: None,
            repo_id: None,
            repo_private: false,
            is_bot_token: false,
            default_branch: String::from("main"),
            poison,
            last_branch_check: None,
            branch_anchor: None,
        })
    }

    // ── Public accessors for Tauri commands ──────────────────────────

    /// Repository owner.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Repository name.
    pub fn repo(&self) -> &str {
        &self.repo
    }

    /// Whether the repository is private.
    pub fn is_private(&self) -> bool {
        self.repo_private
    }

    /// Owner identity for commits (both committer and author fields).
    /// - Installation token (.pem): returns the owner's identity so their avatar appears.
    ///   The bot is added via Co-authored-by trailer in the commit message.
    /// - PAT / Device Flow: returns None, GitHub uses the authenticated user's identity.
    fn owner_identity(&self) -> Option<GitHubCommitter> {
        if self.is_bot_token {
            let email = format!("{}@users.noreply.github.com", self.owner);
            Some(GitHubCommitter {
                name: self.owner.clone(),
                email,
            })
        } else {
            None
        }
    }

    pub fn content_committer(&self) -> Option<GitHubCommitter> {
        self.owner_identity()
    }

    pub fn content_author(&self) -> Option<GitHubCommitter> {
        self.owner_identity()
    }

    /// Append Co-authored-by trailer for bot mode.
    /// This ensures aeroftp[bot] appears as contributor on the commit.
    /// Mutable reference to the HTTP client (for GraphQL calls from commands).
    pub fn client_mut(&mut self) -> &mut client::GitHubHttpClient {
        &mut self.client
    }

    pub fn with_co_author(&self, message: &str) -> String {
        if self.is_bot_token {
            format!(
                "{}\n\nCo-authored-by: aeroftp[bot] <268949222+aeroftp[bot]@users.noreply.github.com>",
                message
            )
        } else {
            message.to_string()
        }
    }

    /// Current write mode.
    pub fn write_mode(&self) -> &GitHubWriteMode {
        &self.write_mode
    }

    // ── Release management ─────────────────────────────────────────

    /// List all releases as virtual directory entries.
    pub async fn list_all_releases(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        list_releases(&mut self.client, &self.owner, &self.repo).await
    }

    /// List assets belonging to a specific release tag.
    pub async fn list_assets_for_release(
        &mut self,
        tag: &str,
    ) -> Result<Vec<RemoteEntry>, ProviderError> {
        list_release_assets(&mut self.client, &self.owner, &self.repo, tag).await
    }

    /// Create a new release.
    pub async fn create_new_release(
        &mut self,
        tag: &str,
        name: &str,
        body: &str,
        draft: bool,
        prerelease: bool,
    ) -> Result<GitHubRelease, ProviderError> {
        create_release(
            &mut self.client,
            &CreateReleaseParams {
                owner: &self.owner,
                repo: &self.repo,
                tag,
                name,
                body,
                draft,
                prerelease,
            },
        )
        .await
    }

    /// Upload a local file as a release asset.
    pub async fn upload_asset(
        &mut self,
        tag: &str,
        local_path: &str,
        asset_name: &str,
    ) -> Result<(), ProviderError> {
        upload_release_asset(
            &mut self.client,
            &self.owner,
            &self.repo,
            tag,
            local_path,
            asset_name,
        )
        .await
    }

    /// Delete an entire release by tag.
    pub async fn delete_release_by_tag(&mut self, tag: &str) -> Result<(), ProviderError> {
        delete_release(&mut self.client, &self.owner, &self.repo, tag).await
    }

    /// Delete a specific asset from a release.
    pub async fn delete_asset(&mut self, tag: &str, asset_name: &str) -> Result<(), ProviderError> {
        delete_release_asset(&mut self.client, &self.owner, &self.repo, tag, asset_name).await
    }

    /// Download a release asset to a local file path.
    pub async fn download_asset(
        &mut self,
        tag: &str,
        asset_name: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        download_release_asset(
            &mut self.client,
            &self.owner,
            &self.repo,
            tag,
            asset_name,
            local_path,
        )
        .await
    }

    /// Atomic batch upload of binary files via GraphQL `createCommitOnBranch`.
    ///
    /// Unlike `batch_commit()` which takes `(String, String)` text content,
    /// this accepts raw `Vec<u8>` for binary files. Uses the content branch
    /// (working branch if branch-workflow is active) and appends co-author
    /// trailer for bot tokens.
    pub async fn batch_upload(
        &mut self,
        message: &str,
        additions: &[(String, Vec<u8>)],
        deletions: &[String],
    ) -> Result<String, ProviderError> {
        self.refuse_stale_write().await?;
        let branch = self.content_branch().to_string();
        let head_oid = graphql::get_head_sha(&mut self.client, &self.owner, &self.repo, &branch)
            .await
            .map_err(ProviderError::from)?;

        let full_message = self.with_co_author(message);

        let params = graphql::BatchCommitParams {
            owner: &self.owner,
            repo: &self.repo,
            branch: &branch,
            head_oid: &head_oid,
            message: &full_message,
            additions,
            deletions,
        };

        graphql::batch_commit(&mut self.client, &params)
            .await
            .map_err(ProviderError::from)
    }

    /// List all branches of the repository.
    pub async fn list_branches(&mut self) -> Result<Vec<serde_json::Value>, ProviderError> {
        let url = format!("{}/branches?per_page=100", self.repo_url());
        let branches: Vec<serde_json::Value> = self
            .client
            .get_paginated_json_array(&url)
            .await
            .map_err(ProviderError::from)?;
        Ok(branches)
    }

    /// Full `{owner}/{repo}` slug.
    fn repo_slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    /// API URL for the repository root.
    fn repo_url(&self) -> String {
        format!(
            "{}/repos/{}/{}",
            self.client.api_base(),
            self.owner,
            self.repo,
        )
    }

    fn branch_api_url(&self, branch: &str) -> String {
        format!(
            "{}/branches/{}",
            self.repo_url(),
            urlencoding::encode(branch),
        )
    }

    fn encoded_branch_for_path(&self) -> String {
        urlencoding::encode(self.active_branch()).into_owned()
    }

    fn encoded_content_branch_for_query(&self) -> String {
        urlencoding::encode(self.content_branch()).into_owned()
    }

    /// The branch every content read and write of the session uses: the
    /// working branch in the branch workflow, else the active one (S3a).
    /// The base (`active_branch`) is read only for what concerns the base
    /// itself: its protection, pull requests into it, the working-branch
    /// name and classification, and the session summary
    /// (`a_content_read_never_names_the_base_branch` keeps it so).
    fn content_branch(&self) -> &str {
        match &self.write_mode {
            GitHubWriteMode::BranchWorkflow { branch } => branch.as_str(),
            _ => self.active_branch(),
        }
    }

    fn contents_query_url(&self, path: &str) -> String {
        self.contents_query_url_on(path, &self.encoded_content_branch_for_query())
    }

    /// [`Self::contents_query_url`] on another branch (`encoded_branch`,
    /// already encoded for a query): the fallback reads the destination
    /// file on the working branch it writes to (X4).
    fn contents_query_url_on(&self, path: &str, encoded_branch: &str) -> String {
        let resolved = Self::normalise_path(path);
        if resolved.is_empty() {
            format!("{}/contents?ref={}", self.repo_url(), encoded_branch)
        } else {
            // Encode each path segment individually: do NOT encode the slashes
            let encoded_path = resolved
                .split('/')
                .map(|seg| urlencoding::encode(seg).into_owned())
                .collect::<Vec<_>>()
                .join("/");
            format!(
                "{}/contents/{}?ref={}",
                self.repo_url(),
                encoded_path,
                encoded_branch,
            )
        }
    }

    fn contents_mutation_url(&self, path: &str) -> String {
        let normalised = Self::normalise_path(path);
        let encoded_path = normalised
            .split('/')
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        format!("{}/contents/{}", self.repo_url(), encoded_path,)
    }

    fn releases_entry(&self) -> RemoteEntry {
        RemoteEntry {
            name: VIRTUAL_RELEASES_DIR.to_string(),
            path: format!("/{}/", VIRTUAL_RELEASES_DIR),
            is_dir: true,
            size: 0,
            modified: None,
            permissions: None,
            owner: self.account_name.clone(),
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: {
                let mut metadata = HashMap::new();
                metadata.insert("virtual".to_string(), "true".to_string());
                metadata.insert("kind".to_string(), "github-releases".to_string());
                metadata
            },
        }
    }

    fn parse_virtual_path(&self, path: &str) -> Option<GitHubVirtualPath> {
        let normalized = Self::normalise_path(path);
        let mut segments = normalized.split('/');
        let root = segments.next()?;
        if root != VIRTUAL_RELEASES_DIR {
            return None;
        }

        match (segments.next(), segments.next(), segments.next()) {
            (None, None, None) => Some(GitHubVirtualPath::ReleasesRoot),
            (Some(tag), None, None) if !tag.is_empty() => {
                Some(GitHubVirtualPath::ReleaseTag(tag.to_string()))
            }
            (Some(tag), Some(asset_name), None) if !tag.is_empty() && !asset_name.is_empty() => {
                Some(GitHubVirtualPath::ReleaseAsset {
                    tag: tag.to_string(),
                    asset_name: asset_name.to_string(),
                })
            }
            _ => None,
        }
    }

    /// Active branch (falls back to default_branch if none specified).
    pub fn active_branch(&self) -> &str {
        if self.branch.is_empty() {
            &self.default_branch
        } else {
            &self.branch
        }
    }

    /// A connected provider whose branch `main` is protected, its API at
    /// `api_origin`: the state `connect` leaves before a working branch is
    /// needed.
    #[cfg(test)]
    pub(crate) fn protected_for_test(api_origin: String) -> Self {
        let mut extra = HashMap::new();
        extra.insert("branch".to_string(), "main".to_string());
        let config = ProviderConfig {
            name: "repo".to_string(),
            provider_type: ProviderType::GitHub,
            host: "o/r".to_string(),
            port: Some(443),
            username: None,
            password: Some("token".to_string()),
            initial_path: Some("/".to_string()),
            extra,
        };
        let mut provider = Self::connected_for_test(&config, "alice", "main");
        provider.client.api_origin_override = Some(api_origin);
        provider.write_mode = GitHubWriteMode::DirectWriteProtected {};
        provider
    }

    /// Two sessions of one account on one repository, without the network:
    /// the first on the protected `main`, the second on its working branch.
    /// For the tests of what a wrapper forwards of each one's identity.
    #[cfg(test)]
    pub(crate) fn on_main_and_on_its_working_branch_for_test() -> (Self, Self) {
        let on_main = Self::protected_for_test("http://127.0.0.1:9".to_string());
        let mut on_branch = Self::protected_for_test("http://127.0.0.1:9".to_string());
        on_branch.write_mode = GitHubWriteMode::BranchWorkflow {
            branch: Self::workflow_branch_name("alice", "main"),
        };
        assert_ne!(on_main.content_branch(), on_branch.content_branch());
        (on_main, on_branch)
    }

    /// A provider in the state `connect` leaves it in, without the network:
    /// the account and the repository's default branch as the API reported
    /// them, the configured branch (or that default) active.
    #[cfg(test)]
    pub(crate) fn connected_for_test(
        config: &ProviderConfig,
        account: &str,
        default_branch: &str,
    ) -> Self {
        let mut provider = Self::new(GitHubConfig::from_provider_config(config).unwrap()).unwrap();
        let test_id = |value: &str| {
            value.bytes().fold(0u64, |id, byte| {
                id.wrapping_mul(31).wrapping_add(byte.into())
            })
        };
        provider.account_email = Some(account.to_string());
        provider.account_id = Some(test_id(account));
        provider.user_login = Some(account.to_string());
        provider.repo_id = Some(test_id(&config.host));
        provider.default_branch = default_branch.to_string();
        if provider.branch.is_empty() {
            provider.branch = provider.default_branch.clone();
        }
        provider.connected = true;
        provider
    }

    fn sanitise_branch_component(value: &str) -> String {
        let mut output = String::with_capacity(value.len());
        let mut last_was_separator = false;

        for ch in value.chars() {
            let valid = ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.');
            if valid {
                output.push(ch.to_ascii_lowercase());
                last_was_separator = false;
            } else if !last_was_separator {
                output.push('-');
                last_was_separator = true;
            }
        }

        let trimmed = output.trim_matches('-').trim_matches('.');
        if trimmed.is_empty() {
            "work".to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// Before every tree write (S2 b): the poison, then, on the working
    /// branch, whether it is still there and not merged. A pull request
    /// merged while the session stayed open (or the branch deleted) would
    /// take the next write onto a branch whose work is done, reviving its
    /// commits: the session is poisoned and refuses, and the next connection
    /// starts afresh. A merge commit leaves the branch BEHIND (nothing
    /// ahead), its tree an older one of the base's: refused the same way.
    /// Only a branch level with the base (just prepared) or ahead of it is
    /// written. Only in the branch workflow.
    ///
    /// The bound. The check is the full classification, because nothing
    /// cheaper sees a merge: a squash or rebase merge moves the BASE, never
    /// the working branch's own ref. It costs one request for a branch that
    /// is only ahead (the comparison), and for one that diverged the
    /// comparison, its tip and one request per 100 pull requests. A write
    /// skips it when the classification is younger than
    /// [`BRANCH_CHECK_WINDOW`], was of the branch this write goes to (the
    /// anchored one), AND the session's last tree-write request got
    /// a success answer (`last_tree_write_ok`: a failed or unanswered write
    /// forces the next check). So while writes succeed, a run of any length
    /// adds at most one classification per window, whatever its number of
    /// files, and nothing between.
    ///
    /// What the window cannot see: a merge (or deletion) of the branch
    /// inside it, after its check. Every write until the window ends can
    /// then land on the merged branch, not only one in the instant between a
    /// check and its write: those commits stay on the working branch, outside
    /// the merged pull request, and the first write after the window is
    /// refused and poisons the session. That refusal holds although those
    /// writes moved the tip past the merged head: the merged head descends
    /// from the session's anchor ([`Self::branch_anchor`]), the tip this
    /// method read at the session's first check of the branch, before the
    /// session wrote there (`&mut self`: no write of the session runs
    /// between the read and the check's end). A deleted branch fails those
    /// writes instead, which ends the window at once. Without the window,
    /// the instant between a check and its write would remain all the same:
    /// the contents API takes no expected branch head.
    ///
    /// A lookup that fails without a definite answer (the network, a 5xx, a
    /// timeout) fails this write with that error and poisons nothing; the
    /// next write checks again, since no check was recorded.
    async fn refuse_stale_write(&mut self) -> Result<(), ProviderError> {
        Self::refuse_when_poisoned(self)?;
        let GitHubWriteMode::BranchWorkflow { branch } = &self.write_mode else {
            return Ok(());
        };
        // The window answers for the branch it checked: a write to another
        // branch is checked (and anchored) on its own.
        let recent = self.client.last_tree_write_ok
            && self
                .last_branch_check
                .is_some_and(|at| at.elapsed() < BRANCH_CHECK_WINDOW)
            && self
                .branch_anchor
                .as_ref()
                .is_some_and(|anchor| anchor.branch == *branch);
        if recent {
            return Ok(());
        }
        let branch = branch.clone();
        let base = self.active_branch().to_string();
        // The anchor never leaves `self` while this check waits on GitHub
        // (CodeRabbit 4576777951, Greptile 4576738872): a check that is
        // cancelled (Stop, a timeout dropping the write) leaves the anchor as
        // it was, and the retry compares with the same tip. What a cancelled
        // check may lose is only the heads it settled (one more comparison
        // later), never the tip. The first check reads the tip before the
        // session's first write there, because no write runs before a check
        // completes: a check cancelled before the anchor is stored leaves
        // none, and the next one reads the tip again, still before any write.
        let anchor = match &self.branch_anchor {
            Some(anchor) if anchor.branch == branch => Some(anchor.tip.clone()),
            _ => match self.branch_tip(&branch).await? {
                Some(tip) => {
                    self.branch_anchor = Some(WorkingBranchAnchor {
                        branch: branch.clone(),
                        tip: tip.clone(),
                        settled: Default::default(),
                        base: AnchoredBase::First,
                    });
                    Some(tip)
                }
                None => None,
            },
        };
        match self
            .classify_working_branch(&base, &branch, anchor.as_deref())
            .await?
        {
            WorkingBranchState::Pending | WorkingBranchState::NotAhead => {
                self.last_branch_check = Some(std::time::Instant::now());
                Ok(())
            }
            WorkingBranchState::Behind
            | WorkingBranchState::Merged
            | WorkingBranchState::Missing => {
                self.last_branch_check = None;
                self.branch_anchor = None;
                self.poison.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(ProviderError::TargetChanged)
            }
        }
    }

    /// Whether `head` was already found, with the anchor of `branch`, not to
    /// descend from it ([`WorkingBranchAnchor::settled`]).
    fn anchor_settled(&self, branch: &str, head: &str) -> bool {
        self.branch_anchor
            .as_ref()
            .is_some_and(|anchor| anchor.branch == branch && anchor.settled.contains(head))
    }

    /// Records, in the provider's own anchor of `branch`, that `head` does
    /// not descend from it: kept as soon as it is learned, so a check
    /// cancelled later keeps what it settled up to there.
    fn settle_with_anchor(&mut self, branch: &str, head: &str) {
        if let Some(anchor) = self
            .branch_anchor
            .as_mut()
            .filter(|anchor| anchor.branch == branch)
        {
            anchor.settled.insert(head.to_string());
        }
    }

    /// The base as the last completed check of `branch`'s anchor saw it.
    fn anchored_base(&self, branch: &str) -> Option<AnchoredBase> {
        self.branch_anchor
            .as_ref()
            .filter(|anchor| anchor.branch == branch)
            .map(|anchor| anchor.base.clone())
    }

    /// Records the base a check of `branch` saw, at the end of that check
    /// (nothing is awaited after it): a check cancelled before it ends leaves
    /// the base it had, and the next one looks again.
    fn record_anchor_base(&mut self, branch: &str, base: Option<String>) {
        if let Some(anchor) = self
            .branch_anchor
            .as_mut()
            .filter(|anchor| anchor.branch == branch)
        {
            anchor.base = base.map_or(AnchoredBase::Unknown, AnchoredBase::Known);
        }
    }

    /// The tip of `branch`; `None` when the API answers 404.
    async fn branch_tip(&mut self, branch: &str) -> Result<Option<String>, ProviderError> {
        match self
            .client
            .get_json::<GitHubBranch>(&self.branch_api_url(branch))
            .await
        {
            Ok(found) => Ok(Some(found.commit.sha)),
            Err(
                GitHubError::PathNotFound(_)
                | GitHubError::RepoNotFound
                | GitHubError::BranchNotFound(_)
                | GitHubError::NotFound(_),
            ) => Ok(None),
            Err(e) => Err(ProviderError::from(e)),
        }
    }

    /// A write of a poisoned session (see `StorageProvider::target_poison`)
    /// is refused here, before any request, its own preparing reads
    /// included. The client refuses any request that is not a read as well.
    pub(crate) fn refuse_when_poisoned(&self) -> Result<(), ProviderError> {
        if self.poison.load(std::sync::atomic::Ordering::SeqCst) {
            Err(ProviderError::TargetChanged)
        } else {
            Ok(())
        }
    }

    /// The working branch the fallback writes to for this account and branch:
    /// the authenticated login's, never the display name's (two accounts can
    /// share one, or have none). Before `connect` there is no login.
    fn own_working_branch(&self) -> Result<String, ProviderError> {
        let login = self
            .user_login
            .as_deref()
            .ok_or(ProviderError::NotConnected)?;
        Ok(Self::workflow_branch_name(login, self.active_branch()))
    }

    /// How far `branch` is ahead of and behind `base` (a branch or a SHA);
    /// `None` when the API answers 404 (the branch is not there).
    async fn compare_with(
        &mut self,
        base: &str,
        branch: &str,
    ) -> Result<Option<GitHubCompare>, ProviderError> {
        let url = format!(
            "{}/compare/{}...{}",
            self.repo_url(),
            urlencoding::encode(base),
            urlencoding::encode(branch)
        );
        match self.client.get_json::<GitHubCompare>(&url).await {
            Ok(compare) => Ok(Some(compare)),
            Err(
                GitHubError::PathNotFound(_)
                | GitHubError::RepoNotFound
                | GitHubError::BranchNotFound(_)
                | GitHubError::NotFound(_),
            ) => Ok(None),
            Err(e) => Err(ProviderError::from(e)),
        }
    }

    /// What a working branch holds against `base` (Q1, Q4).
    ///
    /// Ancestry says "pending" only when the branch is ahead and not behind:
    /// a merge of any kind puts a commit on the base the branch lacks. A
    /// branch that is ahead AND behind is either squash- or rebase-merged
    /// and kept, or pending work whose base moved on, and ancestry cannot
    /// tell them apart; a merged pull request can. The branch is MERGED only
    /// when a pull request from it into `base` was merged with the branch's
    /// current tip as its head (nothing written since). Anything else (an
    /// open one, none, a closed unmerged one, new commits after the merge) is
    /// pending. Only a 404 says the branch is not there; any other answer of
    /// any lookup is an error, never a guess.
    ///
    /// With the writing session's `anchor` (the tip of its
    /// [`WorkingBranchAnchor`]), new
    /// commits after the merge are pending only when the merge came before
    /// the session: a merged pull request whose head descends from the
    /// anchor's tip (or is it) was merged while the session was open, and
    /// the commits after it are the session's own writes in its window, so
    /// the branch is MERGED (CodeRabbit review 5907590915). Only that answer
    /// (`behind_by == 0`) refuses. A head that does not descend from it, and
    /// one whose comparison answers 404 (no history in common with it, or no
    /// longer in the repository), says nothing about a merge in this session:
    /// it is settled in the anchor and not compared again while the anchor
    /// stands. A branch rewritten under the session (its anchor gone) is not
    /// refused for that: it is classified as before this rule. Any other
    /// failure of the comparison is an error. Every page of pull requests is
    /// read, so a merge in the session found on a later page refuses as one
    /// on the first does; settled heads keep that at one comparison per head
    /// per session. Without an anchor (the walk that picks a branch at
    /// connect, the legacy report) the rule is the one above, so a branch
    /// merged before and written since is reused.
    ///
    /// A branch only ahead of the base is checked the same way, with an
    /// anchor: a pull request merged in the session and the base then merged
    /// into the branch leave it ahead and not behind. The merged pull
    /// requests are looked at only when the base moved since the last
    /// completed check (every merge moves it; the comparison names its tip,
    /// [`AnchoredBase`]) or its tip is unknown, so a session with an open
    /// pull request pays nothing more while the base stands still. The one
    /// case that signal does not cover is not this rule's: a pull request
    /// merged before the session's first check, with the base merged into the
    /// branch before it too. That merge is no write of the session; the walk
    /// at connect decided the branch, as it decides any branch merged before.
    async fn classify_working_branch(
        &mut self,
        base: &str,
        branch: &str,
        anchor: Option<&str>,
    ) -> Result<WorkingBranchState, ProviderError> {
        // `base` is a branch name or a tip SHA (S3b); the pull requests are
        // always looked up against the base's name.
        let Some(compare) = self.compare_with(base, branch).await? else {
            return Ok(WorkingBranchState::Missing);
        };
        let base_now = compare.base_commit.as_ref().map(|base| base.sha.clone());
        if compare.ahead_by == 0 {
            if compare.behind_by == 0 {
                self.record_anchor_base(branch, base_now);
                return Ok(WorkingBranchState::NotAhead);
            }
            return Ok(WorkingBranchState::Behind);
        }
        if compare.behind_by == 0 {
            // Ahead only. Without an anchor (the walk) that is pending work.
            // With one, a pull request merged in this session and the base
            // merged into the branch since read the same way (CodeRabbit
            // review 5907590915): the merged pull requests are looked at,
            // unless the base has not moved since the last completed check
            // (nothing can have been merged), or this is the anchor's first
            // check (no merge after the anchor yet).
            let Some(anchor) = anchor else {
                return Ok(WorkingBranchState::Pending);
            };
            let quiet = match (self.anchored_base(branch), &base_now) {
                (Some(AnchoredBase::First), Some(_)) => true,
                (Some(AnchoredBase::Known(seen)), Some(now)) => seen == *now,
                _ => false,
            };
            if !quiet && self.merged_in_session(branch, Some(anchor), None).await? {
                return Ok(WorkingBranchState::Merged);
            }
            self.record_anchor_base(branch, base_now);
            return Ok(WorkingBranchState::Pending);
        }
        let tip = self
            .client
            .get_json::<GitHubBranch>(&self.branch_api_url(branch))
            .await
            .map_err(ProviderError::from)?
            .commit
            .sha;
        if self.merged_in_session(branch, anchor, Some(&tip)).await? {
            return Ok(WorkingBranchState::Merged);
        }
        self.record_anchor_base(branch, base_now);
        Ok(WorkingBranchState::Pending)
    }

    /// Whether a pull request from `branch` into the base was merged with
    /// `tip` as its head (when given), or, with the session's `anchor`, with
    /// a head that descends from it. Every page (S2 a): a merged pull request
    /// on a later page is as merged as one on the first. A page shorter than
    /// asked is the last.
    async fn merged_in_session(
        &mut self,
        branch: &str,
        anchor: Option<&str>,
        tip: Option<&str>,
    ) -> Result<bool, ProviderError> {
        const PER_PAGE: usize = 100;
        for page in 1.. {
            let url = format!(
                "{}/pulls?state=all&head={}&base={}&per_page={PER_PAGE}&page={page}",
                self.repo_url(),
                urlencoding::encode(&format!("{}:{}", self.owner, branch)),
                urlencoding::encode(self.active_branch()),
            );
            let pulls: Vec<GitHubPullRequest> = self
                .client
                .get_json(&url)
                .await
                .map_err(ProviderError::from)?;
            for pr in pulls.iter().filter(|pr| pr.merged_at.is_some()) {
                if tip == Some(pr.head.sha.as_str()) {
                    return Ok(true);
                }
                let Some(anchor) = anchor else {
                    continue;
                };
                if self.anchor_settled(branch, &pr.head.sha) {
                    continue;
                }
                match self.compare_with(anchor, &pr.head.sha).await? {
                    Some(compare) if compare.behind_by == 0 => return Ok(true),
                    _ => self.settle_with_anchor(branch, &pr.head.sha),
                }
            }
            if pulls.len() < PER_PAGE {
                break;
            }
        }
        Ok(false)
    }

    /// The candidate working branches that exist: one
    /// `GET /git/matching-refs/heads/<name>` lists every branch whose name
    /// starts with the account's working-branch name, `-2` to `-9` included,
    /// so no candidate needs a request of its own to say it is missing.
    async fn existing_working_branches(
        &mut self,
        own: &str,
    ) -> Result<std::collections::HashSet<String>, ProviderError> {
        #[derive(serde::Deserialize)]
        struct MatchingRef {
            #[serde(rename = "ref")]
            name: String,
        }
        let url = format!("{}/git/matching-refs/heads/{own}", self.repo_url());
        let refs: Vec<MatchingRef> = self
            .client
            .get_json(&url)
            .await
            .map_err(ProviderError::from)?;
        Ok(refs
            .into_iter()
            .filter_map(|r| r.name.strip_prefix("refs/heads/").map(str::to_string))
            .collect())
    }

    /// The working branch for this account and base, and what it holds (Q1,
    /// Q4, B). Every candidate name (`workflow_branch_name`, then `-2` to
    /// `-9`) is looked at, not only up to the first gap: a merged original
    /// deleted on GitHub must not hide the pending work of a later one. The
    /// rule: the first PENDING candidate, if any (connect adopts it, a
    /// refused write goes there); with none pending, the first with nothing
    /// ahead (NOT AHEAD, or BEHIND and fast-forwarded), else the first
    /// missing name (created from the base). A MERGED one (squash- or
    /// rebase-merged) is never written again; one merged with a merge commit
    /// is BEHIND and is reused, fast-forwarded first (R2). The cost is one
    /// listing, plus
    /// one compare per candidate that exists (and the pull-request lookup
    /// only for a diverged one): one request when there is none.
    ///
    /// `None` when every name is merged: only a refused write needing a new
    /// branch reports that ([`Self::allocate_working_branch`]); discovery
    /// at connect just finds nothing pending (C1).
    async fn current_working_branch(
        &mut self,
        base: &str,
    ) -> Result<Option<(String, WorkingBranchState)>, ProviderError> {
        let own = self.own_working_branch()?;
        let existing = self.existing_working_branches(&own).await?;
        let mut states = Vec::new();
        for n in 1..=WORKING_BRANCH_CANDIDATES {
            let name = if n == 1 {
                own.clone()
            } else {
                format!("{own}-{n}")
            };
            let state = if existing.contains(&name) {
                self.classify_working_branch(base, &name, None).await?
            } else {
                WorkingBranchState::Missing
            };
            if state == WorkingBranchState::Pending {
                return Ok(Some((name, state)));
            }
            states.push((name, state));
        }
        let nothing_ahead = states.iter().find(|(_, state)| {
            matches!(
                state,
                WorkingBranchState::NotAhead | WorkingBranchState::Behind
            )
        });
        let missing = states
            .iter()
            .find(|(_, state)| *state == WorkingBranchState::Missing);
        Ok(nothing_ahead.or(missing).cloned())
    }

    /// The branch a refused write goes to ([`Self::current_working_branch`]),
    /// or the refusal when every name is merged: the one place that is
    /// reported (C1).
    async fn allocate_working_branch(
        &mut self,
        base_tip: &str,
    ) -> Result<(String, WorkingBranchState), ProviderError> {
        match self.current_working_branch(base_tip).await? {
            Some(found) => Ok(found),
            None => {
                let own = self.own_working_branch()?;
                Err(ProviderError::InvalidConfig(format!(
                    "The working branches {own} to {own}-{WORKING_BRANCH_CANDIDATES} were all \
                     merged and kept: delete the merged ones on GitHub to write again"
                )))
            }
        }
    }

    /// One decision, at connect (A1, point 1): a protected branch whose
    /// working branch holds PENDING work ([`Self::classify_working_branch`])
    /// starts the session on that working branch. The listing, the target
    /// identity and every write are the working branch's from the first
    /// request, so no session switches tree half way, and a sync of many
    /// files to a protected repository is not stopped after its first one
    /// at every connection. A merged, empty or missing one leaves the
    /// session on the protected branch (R2, Q1, Q4). Any failed lookup fails
    /// the connect rather than guess. A pending branch named the way the
    /// earlier releases named it is reported, never adopted
    /// ([`Self::report_legacy_working_branch`]).
    async fn start_on_existing_working_branch(&mut self) -> Result<(), ProviderError> {
        // Nothing pending (every name merged included): the session stays
        // on the protected branch; browsing and reads work (C1).
        let base = self.active_branch().to_string();
        if let Some((branch, WorkingBranchState::Pending)) =
            self.current_working_branch(&base).await?
        {
            self.write_mode = GitHubWriteMode::BranchWorkflow { branch };
        }
        self.report_legacy_working_branch(&base).await
    }

    /// The one place a working branch is named (P7, P8):
    /// `aeroftp/<login>/<base>-<tag>`. The login is the authenticated one
    /// (GitHub logins are unique and case-insensitive, so lowercasing keeps
    /// them apart). The readable login and base are sanitised, which maps
    /// `release/x`, `release-x` and `Release-X` to one string, and a GitHub
    /// App's `x[bot]` to a user's `x-bot`, so `<tag>`, the first 16 hex
    /// digits of the SHA-256 of the login (lowercased) and the EXACT base
    /// name (S2 e), tells them apart.
    /// A branch named under the scheme of the releases before it
    /// (`aeroftp/<sanitised display name>/<sanitised base>`, no tag:
    /// [`Self::legacy_working_branch_name`]) is neither adopted nor written
    /// again; a connect that finds one with commits its base lacks says so
    /// ([`Self::report_legacy_working_branch`]).
    fn workflow_branch_name(user_login: &str, base_branch: &str) -> String {
        use sha2::Digest;
        // The login AND the exact base (S2 e): a GitHub App's
        // `x[bot]` and a user `x-bot` sanitise to one readable login, and
        // the tag still tells them apart. A NUL cannot occur in either.
        // The login lowercased: GitHub logins are case-insensitive, so
        // `Alice` and `alice` are one account and one branch.
        let mut hasher = sha2::Sha256::new();
        hasher.update(user_login.to_ascii_lowercase().as_bytes());
        hasher.update([0]);
        hasher.update(base_branch.as_bytes());
        let digest = hasher.finalize();
        let tag: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!(
            "aeroftp/{}/{}-{}",
            Self::sanitise_branch_component(user_login),
            Self::sanitise_branch_component(base_branch),
            tag,
        )
    }

    /// The name every release from v3.8.0 to v4.2.7 gave the working branch
    /// (one form throughout): `aeroftp/<display name>/<base>`, both
    /// sanitised by [`Self::sanitise_branch_component`], the display name
    /// being the account's profile name (`account_name`, `AeroFTP App` for
    /// an installation token), or `aeroftp` when it has none. Not the login:
    /// two accounts can share a display name, so the branch may be another
    /// account's.
    fn legacy_working_branch_name(&self) -> String {
        format!(
            "aeroftp/{}/{}",
            Self::sanitise_branch_component(self.account_name.as_deref().unwrap_or("aeroftp")),
            Self::sanitise_branch_component(self.active_branch()),
        )
    }

    /// CodeRabbit 4573911765: the working branch a released version made
    /// ([`Self::legacy_working_branch_name`]) is never adopted nor written
    /// (the new naming stands, and the user may get a second pull request),
    /// but when it holds commits `base` lacks (PENDING), the user is told
    /// that work is not in this session. A merged one, or one with nothing
    /// ahead, is not reported. Looked up by its exact name, never as a
    /// prefix: one request, a 404 being no such branch; any other failure
    /// fails the connect, as the other lookups of the working branch do.
    /// The text is AeroFTP's: the branch names in it are sanitised, and
    /// nothing else the server sent is in it. It goes through the provider
    /// warnings ([`crate::providers::report_warning`]), which the CLI prints
    /// and MCP returns with the call, and to the log.
    async fn report_legacy_working_branch(&mut self, base: &str) -> Result<(), ProviderError> {
        let legacy = self.legacy_working_branch_name();
        let url = format!("{}/git/ref/heads/{legacy}", self.repo_url());
        match self.client.get_json::<serde_json::Value>(&url).await {
            Ok(_) => {}
            Err(
                GitHubError::PathNotFound(_)
                | GitHubError::RepoNotFound
                | GitHubError::BranchNotFound(_)
                | GitHubError::NotFound(_),
            ) => return Ok(()),
            Err(e) => return Err(ProviderError::from(e)),
        }
        if self.classify_working_branch(base, &legacy, None).await? != WorkingBranchState::Pending {
            return Ok(());
        }
        let message = format!(
            "GitHub: a working branch named {legacy}, as earlier AeroFTP versions named it, \
             has commits the protected branch does not. This session neither shows them nor \
             writes there: a write the protected branch refuses goes to a working branch \
             chosen at that write. If that work is yours, open a pull request from {legacy} \
             on GitHub to keep it."
        );
        log::warn!("{message}");
        crate::providers::report_warning(message);
        Ok(())
    }

    /// The working branch a refused write goes to, made ready against ONE
    /// base tip (S3b, T1): the walk classifies every candidate against
    /// `base_tip`; a PENDING one is written as it is, a NOT AHEAD or BEHIND
    /// one is fast-forwarded to `base_tip` (no force; nothing to move when
    /// it is already there), a MISSING one is created at it. When GitHub answers that another client changed the branch in
    /// between (the create refused because it now exists, the fast-forward
    /// refused because it moved), the walk runs again against the same tip:
    /// a branch behind is fast-forwarded, a merged one gives the next name or
    /// the refusal, a diverged pending one is adopted. Nothing is ever taken
    /// as ready on the strength of a lookup alone. The walks are bounded:
    /// each extra one follows such an answer, and if the branch keeps
    /// changing the write is refused with nothing written.
    async fn prepare_working_branch(&mut self, base_tip: &str) -> Result<String, ProviderError> {
        for _ in 0..=WORKING_BRANCH_CANDIDATES {
            let (branch, state) = self.allocate_working_branch(base_tip).await?;
            let ready = match state {
                WorkingBranchState::Pending => true,
                WorkingBranchState::NotAhead | WorkingBranchState::Behind => {
                    self.fast_forward_to(&branch, base_tip).await?
                }
                WorkingBranchState::Missing => self.create_branch_at(&branch, base_tip).await?,
                // The walk never names a merged branch.
                WorkingBranchState::Merged => {
                    return Err(ProviderError::InvalidConfig(format!(
                        "The working branch {branch} is merged"
                    )))
                }
            };
            if ready {
                return Ok(branch);
            }
        }
        Err(ProviderError::TransferFailed(
            "The working branch kept changing on GitHub while it was being prepared; \
             nothing was written. Try again."
                .to_string(),
        ))
    }

    /// Create `branch` at `base_sha`: `true` when created. GitHub refuses a
    /// ref that already exists with a 422, which the client maps to
    /// `ApiError { status: 422 }`; the branch is looked up again instead of
    /// reading the message (#1506 row 164). There now: `false`, another
    /// client made it, and [`Self::prepare_working_branch`] classifies it
    /// again (T1). Not there: the refusal stands. Any other failure of the
    /// lookup (a timeout, a login) is the caller's to handle, not hidden
    /// behind the refusal (CodeRabbit, #1520).
    async fn create_branch_at(
        &mut self,
        branch: &str,
        base_sha: &str,
    ) -> Result<bool, ProviderError> {
        let body = serde_json::json!({
            "ref": format!("refs/heads/{}", branch),
            "sha": base_sha,
        });
        match self
            .client
            .post_json::<serde_json::Value>(&format!("{}/git/refs", self.repo_url()), &body)
            .await
        {
            Ok(_) => Ok(true),
            Err(
                refused @ (GitHubError::Unprocessable(_)
                | GitHubError::ApiError { status: 422, .. }),
            ) => match self
                .client
                .get_json::<GitHubBranch>(&self.branch_api_url(branch))
                .await
            {
                Ok(_) => Ok(false),
                Err(
                    GitHubError::PathNotFound(_)
                    | GitHubError::RepoNotFound
                    | GitHubError::BranchNotFound(_)
                    | GitHubError::NotFound(_),
                ) => Err(ProviderError::from(refused)),
                Err(lookup) => Err(ProviderError::from(lookup)),
            },
            Err(e) => Err(ProviderError::from(e)),
        }
    }

    /// Move a working branch with nothing ahead (NOT AHEAD or BEHIND) up to
    /// `base_sha` (R2): a write on a
    /// branch behind the base would land on an older tree. A plain update
    /// with no force, which GitHub accepts only as a fast forward. `true`
    /// when the branch is at `base_sha` (moved, or already there). `false`
    /// when it changed since its classification (now ahead, deleted, or the
    /// update refused as not a fast forward): [`Self::prepare_working_branch`]
    /// classifies it again against the same tip (T1).
    async fn fast_forward_to(
        &mut self,
        branch: &str,
        base_sha: &str,
    ) -> Result<bool, ProviderError> {
        let Some(compare) = self.compare_with(base_sha, branch).await? else {
            return Ok(false);
        };
        if compare.ahead_by > 0 {
            return Ok(false);
        }
        if compare.behind_by == 0 {
            return Ok(true);
        }
        let url = format!(
            "{}/git/refs/heads/{}",
            self.repo_url(),
            urlencoding::encode(branch)
        );
        match self
            .client
            .patch_json(&url, &serde_json::json!({"sha": base_sha, "force": false}))
            .await
        {
            Ok(_) => Ok(true),
            Err(GitHubError::Unprocessable(_) | GitHubError::ApiError { status: 422, .. }) => {
                Ok(false)
            }
            Err(e) => Err(ProviderError::from(e)),
        }
    }

    /// Return the current working branch when branch workflow mode is active.
    pub fn working_branch(&self) -> Option<&str> {
        match &self.write_mode {
            GitHubWriteMode::BranchWorkflow { branch } => Some(branch.as_str()),
            _ => None,
        }
    }

    /// Create a pull request from the active working branch back to the base branch.
    pub async fn create_pull_request(
        &mut self,
        title: &str,
        body: Option<&str>,
        draft: bool,
    ) -> Result<GitHubPullRequest, ProviderError> {
        let working_branch = self.working_branch().ok_or_else(|| {
            ProviderError::NotSupported(
                "Pull request creation is only available in GitHub branch workflow mode"
                    .to_string(),
            )
        })?;

        log::info!(
            "GitHub: creating PR '{}' ({} -> {})",
            title,
            working_branch,
            self.active_branch()
        );

        let payload = serde_json::json!({
            "title": title,
            "head": format!("{}:{}", self.owner, working_branch),
            "base": self.active_branch(),
            "body": body.unwrap_or_default(),
            "draft": draft,
            "maintainer_can_modify": true,
        });

        let pr = self
            .client
            .post_json::<GitHubPullRequest>(&format!("{}/pulls", self.repo_url()), &payload)
            .await
            .map_err(ProviderError::from)?;

        log::info!("GitHub: PR #{} created: {}", pr.number, pr.html_url);
        Ok(pr)
    }

    /// Reuse an existing open pull request for the working branch, or create one.
    pub async fn ensure_pull_request(
        &mut self,
        title: &str,
        body: Option<&str>,
        draft: bool,
    ) -> Result<GitHubPullRequest, ProviderError> {
        let working_branch = self.working_branch().ok_or_else(|| {
            ProviderError::NotSupported(
                "Pull request creation is only available in GitHub branch workflow mode"
                    .to_string(),
            )
        })?;

        let url = format!(
            "{}/pulls?state=open&head={}&base={}",
            self.repo_url(),
            urlencoding::encode(&format!("{}:{}", self.owner, working_branch)),
            urlencoding::encode(self.active_branch()),
        );

        let existing: Vec<GitHubPullRequest> = self
            .client
            .get_json(&url)
            .await
            .map_err(ProviderError::from)?;

        if let Some(pr) = existing.into_iter().next() {
            log::info!("GitHub: found existing PR #{}: {}", pr.number, pr.html_url);
            return Ok(pr);
        }

        self.create_pull_request(title, body, draft).await
    }

    /// Store a SHA in the cache for later use by update/delete operations.
    fn cache_sha(&mut self, path: &str, sha: &str) {
        self.sha_cache.insert(
            (self.content_branch().to_string(), path.to_string()),
            sha.to_string(),
        );
    }

    /// Look up a cached SHA for a path on the active branch.
    fn get_cached_sha(&self, path: &str) -> Option<&String> {
        self.sha_cache
            .get(&(self.content_branch().to_string(), path.to_string()))
    }

    /// Normalise a path: strip leading `/`, collapse `//`, resolve `..`.
    pub(crate) fn normalise_path(path: &str) -> String {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() || trimmed == "." {
            return String::new();
        }

        let mut segments: Vec<&str> = Vec::new();
        for seg in trimmed.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    segments.pop();
                }
                s => segments.push(s),
            }
        }
        segments.join("/")
    }

    /// Resolve a potentially relative path against `current_path`.
    fn resolve_path(&self, path: &str) -> String {
        let is_absolute = path.starts_with('/');
        let clean = path.trim_matches('/');
        if clean.is_empty() || clean == "." {
            // "/" means root (empty internal path), "." or "" means current dir
            if is_absolute {
                return String::new();
            }
            return self.current_path.clone();
        }
        if is_absolute || self.current_path.is_empty() {
            return Self::normalise_path(clean);
        }
        Self::normalise_path(&format!("{}/{}", self.current_path, clean))
    }

    // ── GitHub Pages ─────────────────────────────────────────────

    /// Get Pages site info. Returns Ok(None) if Pages is not enabled.
    pub async fn get_pages_info(&mut self) -> Result<Option<pages::PagesSite>, ProviderError> {
        match pages::get_pages_site(&mut self.client, &self.owner, &self.repo).await {
            Ok(site) => Ok(Some(site)),
            Err(GitHubError::NotFound(_))
            | Err(GitHubError::RepoNotFound)
            | Err(GitHubError::PathNotFound(_))
            | Err(GitHubError::ApiError { status: 404, .. }) => Ok(None),
            Err(e) => Err(ProviderError::from(e)),
        }
    }

    /// List recent Pages builds.
    pub async fn list_pages_builds(&mut self) -> Result<Vec<pages::PagesBuild>, ProviderError> {
        pages::list_pages_builds(&mut self.client, &self.owner, &self.repo)
            .await
            .map_err(ProviderError::from)
    }

    /// Trigger a Pages rebuild (legacy build_type only).
    pub async fn trigger_pages_build(&mut self) -> Result<pages::PagesBuildStatus, ProviderError> {
        pages::request_build(&mut self.client, &self.owner, &self.repo)
            .await
            .map_err(ProviderError::from)
    }

    /// Update Pages configuration.
    pub async fn update_pages_config(
        &mut self,
        cname: Option<&str>,
        https_enforced: Option<bool>,
        source_branch: Option<&str>,
        source_path: Option<&str>,
    ) -> Result<(), ProviderError> {
        pages::update_pages_config(
            &mut self.client,
            &self.owner,
            &self.repo,
            cname,
            https_enforced,
            source_branch,
            source_path,
        )
        .await
        .map_err(ProviderError::from)
    }

    /// Check DNS health for custom domain.
    pub async fn pages_health_check(&mut self) -> Result<pages::PagesHealthCheck, ProviderError> {
        pages::get_health_check(&mut self.client, &self.owner, &self.repo)
            .await
            .map_err(ProviderError::from)
    }

    // ── GitHub Actions ────────────────────────────────────────────

    /// List recent workflow runs.
    pub async fn list_actions_runs(
        &mut self,
        branch: Option<&str>,
        per_page: u8,
    ) -> Result<Vec<actions::WorkflowRunInfo>, ProviderError> {
        actions::list_workflow_runs(&mut self.client, &self.owner, &self.repo, branch, per_page)
            .await
            .map_err(ProviderError::from)
    }

    /// Re-run a workflow.
    pub async fn rerun_actions_workflow(&mut self, run_id: u64) -> Result<(), ProviderError> {
        actions::rerun_workflow(&mut self.client, &self.owner, &self.repo, run_id)
            .await
            .map_err(ProviderError::from)
    }

    /// Re-run only failed jobs.
    pub async fn rerun_failed_jobs(&mut self, run_id: u64) -> Result<(), ProviderError> {
        actions::rerun_failed_jobs(&mut self.client, &self.owner, &self.repo, run_id)
            .await
            .map_err(ProviderError::from)
    }

    /// Cancel an in-progress workflow run.
    pub async fn cancel_actions_run(&mut self, run_id: u64) -> Result<(), ProviderError> {
        actions::cancel_workflow_run(&mut self.client, &self.owner, &self.repo, run_id)
            .await
            .map_err(ProviderError::from)
    }
}

#[async_trait]
impl StorageProvider for GitHubProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::GitHub
    }

    fn display_name(&self) -> String {
        format!("GitHub ({})", self.repo_slug())
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn target_poison(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        Some(self.poison.clone())
    }

    /// The account, the repository and the branch the listing reads
    /// (`content_branch`: the configured branch, the repository's default
    /// one resolved at connect, or the workflow branch). Another branch of
    /// the same repository is another tree, so a sync index of one never
    /// serves the other as a baseline.
    fn sync_namespace_identity(&self) -> Option<String> {
        let branch = self.content_branch();
        // Before connect the default branch is unknown: no identity.
        (self.connected && !branch.is_empty() && self.repo_id.is_some()).then(|| {
            let account = self
                .account_id
                .map(serde_json::Value::from)
                .unwrap_or_else(|| serde_json::Value::String("installation".into()));
            serde_json::json!(["github", account, self.repo_id, branch]).to_string()
        })
    }

    fn durable_account_identity(&self) -> Option<String> {
        self.account_id
            .filter(|_| self.connected)
            .map(|account_id| serde_json::json!(["github", account_id]).to_string())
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

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        self.repo_id = None;
        // 1. Validate token: try GET /user first (PAT/Device Flow),
        //    fallback to GET /app for installation tokens
        let user_login: String;
        let account_email: Option<String>;
        match self
            .client
            .get_json::<GitHubUser>(&format!("{}/user", self.client.api_base()))
            .await
        {
            Ok(user) => {
                user_login = user.login.clone();
                self.account_id = Some(user.id.ok_or_else(|| {
                    ProviderError::ParseError("GitHub /user response missing id".into())
                })?);
                self.user_login = Some(user.login.clone());
                self.account_name = user.name.clone();
                account_email = user.email.clone().or(Some(user.login.clone()));
            }
            Err(e) => {
                // Distinguish: 401 Unauthorized → likely installation token
                // Other errors (network, rate limit) → propagate
                let is_auth_error = matches!(
                    &e,
                    GitHubError::Unauthorized | GitHubError::InsufficientPermissions(_)
                );
                if !is_auth_error {
                    // Network error, rate limit, etc.: not a token type issue
                    return Err(ProviderError::from(e));
                }
                // Installation token: GET /user returns 401, but repo access works
                log::info!("GitHub: user endpoint returned 401, treating as installation token");
                user_login = "aeroftp[bot]".to_string();
                self.user_login = Some(user_login.clone());
                self.account_name = Some("AeroFTP App".to_string());
                account_email = Some("aeroftp[bot]@users.noreply.github.com".to_string());
            }
        }

        // 2. Resolve repo via GET /repos/{owner}/{repo}
        let repo: GitHubRepo = self
            .client
            .get_json(&self.repo_url())
            .await
            .map_err(ProviderError::from)?;

        self.repo_id = Some(repo.id.ok_or_else(|| {
            ProviderError::ParseError("GitHub repository response missing id".into())
        })?);
        self.default_branch = repo.default_branch;
        self.repo_private = repo.private;
        self.repo_size = Some(repo.size * 1024); // KB → bytes

        // If no branch was specified, use the repo's default.
        if self.branch.is_empty() {
            self.branch = self.default_branch.clone();
        }

        // 3. Detect write mode
        // Installation tokens report push:false even with contents:write: override for bot tokens
        let is_installation_token = user_login.ends_with("[bot]");
        self.is_bot_token = is_installation_token;
        let can_push = if is_installation_token {
            true // Installation tokens have the permissions granted to the app
        } else {
            repo.permissions.as_ref().map(|p| p.push).unwrap_or(false)
        };

        if !can_push {
            self.write_mode = GitHubWriteMode::ReadOnly {
                reason: "Token does not have push access to this repository".to_string(),
            };
        } else {
            // Check if the target branch is protected
            let branch_url = format!(
                "{}/branches/{}",
                self.repo_url(),
                self.encoded_branch_for_path(),
            );
            match self.client.get_json::<GitHubBranch>(&branch_url).await {
                Ok(branch_info) => {
                    if branch_info.protected {
                        // Branch is protected, but user/app might have bypass.
                        // Use DirectWriteProtected: attempts direct push first,
                        // falls back to BranchWorkflow if the write is rejected.
                        log::info!(
                            "GitHub: branch '{}' is protected: will attempt direct write (bypass), fallback to working branch if rejected",
                            self.active_branch()
                        );
                        self.write_mode = GitHubWriteMode::DirectWriteProtected {};
                        self.start_on_existing_working_branch().await?;
                    } else {
                        self.write_mode = GitHubWriteMode::DirectWrite;
                    }
                }
                Err(GitHubError::PathNotFound(_) | GitHubError::RepoNotFound) => {
                    // Branch doesn't exist yet: we'll create it on first write.
                    self.write_mode = GitHubWriteMode::DirectWrite;
                }
                Err(e) => {
                    // Non-fatal: default to direct write, will fail on push if wrong.
                    log::warn!(
                        "GitHub: could not check branch protection for '{}': {}",
                        self.active_branch(),
                        e
                    );
                    self.write_mode = GitHubWriteMode::DirectWrite;
                }
            }
        }

        self.account_email = account_email;
        self.connected = true;

        log::info!(
            "GitHub: connected to {} as {} (branch: {}, write_mode: {:?}, size: {} KB, private: {})",
            self.repo_slug(),
            user_login,
            self.content_branch(),
            self.write_mode,
            repo.size,
            self.repo_private,
        );

        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.repo_id = None;
        self.sha_cache.clear();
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

        if let Some(virtual_path) = self.parse_virtual_path(&resolved) {
            return match virtual_path {
                GitHubVirtualPath::ReleasesRoot => {
                    list_releases(&mut self.client, &self.owner, &self.repo).await
                }
                GitHubVirtualPath::ReleaseTag(tag) => {
                    list_release_assets(&mut self.client, &self.owner, &self.repo, &tag).await
                }
                GitHubVirtualPath::ReleaseAsset { tag, asset_name } => {
                    let release =
                        get_release_info(&mut self.client, &self.owner, &self.repo, &tag).await?;
                    let asset = release
                        .assets
                        .iter()
                        .find(|asset| asset.name == asset_name)
                        .ok_or_else(|| {
                            ProviderError::NotFound(format!(
                                "Asset '{}' not found in release '{}'",
                                asset_name, tag
                            ))
                        })?;
                    Ok(vec![asset_to_entry(asset, &tag)])
                }
            };
        }

        let url = self.contents_query_url(&resolved);

        let items: Vec<GitHubContent> = self
            .client
            .get_json_at(&url, &resolved)
            .await
            .map_err(ProviderError::from)?;

        if items.len() >= 1000 {
            // Not a ParseError, which a search skips as that folder's own: the
            // matches left out would read as a complete result.
            return Err(ProviderError::Other(
                "GitHub Contents listing reached the 1000-entry cap; completeness cannot be verified".into()
            ));
        }
        let mut entries = Vec::with_capacity(items.len());
        for item in &items {
            let is_dir = item.content_type == "dir";
            // Absolute: a relative one would be read from the current folder.
            let entry_path = if resolved.is_empty() {
                format!("/{}", item.name)
            } else {
                format!("/{}/{}", resolved, item.name)
            };

            // Cache SHA for later update/delete operations.
            self.cache_sha(&item.path, &item.sha);

            entries.push(RemoteEntry {
                name: item.name.clone(),
                path: entry_path,
                is_dir,
                size: item.size.unwrap_or(0),
                modified: None, // Contents API doesn't return mtime
                permissions: None,
                owner: self.account_name.clone(),
                group: None,
                is_symlink: item.content_type == "symlink",
                link_target: None,
                mime_type: None,
                metadata: {
                    let mut m = HashMap::new();
                    m.insert("sha".to_string(), item.sha.clone());
                    if let Some(ref url) = item.html_url {
                        m.insert("html_url".to_string(), url.clone());
                    }
                    if item.content_type == "submodule" {
                        m.insert("submodule".to_string(), "true".to_string());
                    }
                    m
                },
            });
        }

        if resolved.is_empty()
            && !entries
                .iter()
                .any(|entry| entry.name == VIRTUAL_RELEASES_DIR)
        {
            entries.push(self.releases_entry());
        }

        Ok(entries)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        if self.current_path.is_empty() {
            Ok("/".to_string())
        } else {
            Ok(format!("/{}", self.current_path))
        }
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);

        if self.parse_virtual_path(&resolved).is_some() {
            self.list(path).await?;
            self.current_path = resolved;
            return Ok(());
        }

        // Verify the path exists and is a directory (by listing it).
        if !resolved.is_empty() {
            let url = self.contents_query_url(&resolved);
            // A successful list response means the dir exists.
            let _: Vec<GitHubContent> = self
                .client
                .get_json_at(&url, &resolved)
                .await
                .map_err(ProviderError::from)?;
        }

        self.current_path = resolved;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        if self.current_path.is_empty() {
            return Ok(());
        }
        if let Some(pos) = self.current_path.rfind('/') {
            self.current_path = self.current_path[..pos].to_string();
        } else {
            self.current_path = String::new();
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
        let resolved = self.resolve_path(remote_path);

        if let Some(GitHubVirtualPath::ReleaseAsset { tag, asset_name }) =
            self.parse_virtual_path(&resolved)
        {
            return download_release_asset(
                &mut self.client,
                &self.owner,
                &self.repo,
                &tag,
                &asset_name,
                local_path,
            )
            .await;
        }

        // Get file metadata to find the download URL.
        let url = self.contents_query_url(&resolved);
        let content: GitHubContent = self
            .client
            .get_json_at(&url, &resolved)
            .await
            .map_err(ProviderError::from)?;

        let download_url = content.download_url.ok_or_else(|| {
            ProviderError::TransferFailed(format!(
                "No download URL for '{}' (might be a directory or submodule)",
                resolved,
            ))
        })?;

        // QA-GH-002: Stream to disk instead of buffering entire file in memory
        let total_size = content.size.unwrap_or(0);
        let resp = self
            .client
            .get_raw(&download_url)
            .await
            .map_err(ProviderError::from)?;

        let content_len = resp.content_length().unwrap_or(total_size);
        let mut stream = Box::pin(crate::transfer_dag::throttle::throttle_stream(
            resp.bytes_stream(),
            crate::transfer_dag::governor::TransferDirection::Download,
        ));
        let mut atomic = crate::providers::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let mut downloaded: u64 = 0;

        use futures_util::StreamExt;
        while let Some(chunk_result) = stream.next().await {
            let chunk = chunk_result.map_http_err(|e| {
                ProviderError::TransferFailed(format!("Download stream error: {}", e))
            })?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(ProviderError::IoError)?;
            downloaded += chunk.len() as u64;
            if let Some(ref cb) = on_progress {
                cb(downloaded, content_len);
            }
        }

        atomic.commit().await.map_err(ProviderError::IoError)?;
        Ok(())
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(remote_path);

        if self.parse_virtual_path(&resolved).is_some() {
            return Err(ProviderError::NotSupported(
                "Byte reads are not supported for virtual GitHub release paths".to_string(),
            ));
        }

        let url = self.contents_query_url(&resolved);
        let content: GitHubContent = self
            .client
            .get_json_at(&url, &resolved)
            .await
            .map_err(ProviderError::from)?;

        // For files < 1 MB the content is inline as base64.
        if let Some(ref b64) = content.content {
            let clean = b64.replace('\n', "");
            return base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &clean)
                .map_err(|e| ProviderError::TransferFailed(format!("base64 decode: {}", e)));
        }

        // Otherwise use the raw download URL.
        let download_url = content.download_url.ok_or_else(|| {
            ProviderError::TransferFailed(format!("No download URL for '{}'", resolved,))
        })?;

        self.client
            .get_raw_bytes(&download_url)
            .await
            .map_err(ProviderError::from)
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
        if let Some(GitHubVirtualPath::ReleaseAsset { tag, asset_name }) =
            self.parse_virtual_path(&resolved)
        {
            return upload_release_asset(
                &mut self.client,
                &self.owner,
                &self.repo,
                &tag,
                local_path,
                &asset_name,
            )
            .await;
        }
        // A release (an asset, a tag) is not the session's tree: it was
        // dispatched above, and only a tree write is refused after a
        // fallback (Q2), as the client's own check allows it.
        self.refuse_stale_write().await?;

        // Enforce write mode.
        if let GitHubWriteMode::ReadOnly { ref reason } = self.write_mode {
            return Err(ProviderError::PermissionDenied(reason.clone()));
        }

        let data = tokio::fs::read(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        let total = data.len() as u64;

        // GitHub Contents API limit: 100 MB.
        const MAX_CONTENT_SIZE: u64 = 100 * 1024 * 1024;
        if total > MAX_CONTENT_SIZE {
            return Err(ProviderError::TransferFailed(format!(
                "File size ({:.1} MB) exceeds GitHub's 100 MB limit. Use Releases for large files.",
                total as f64 / 1_048_576.0,
            )));
        }

        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &data);
        drop(data); // QA-GH-003: free raw buffer immediately: only base64 remains in memory

        // Check if the file already exists (need its SHA for update).
        let sha = self.get_cached_sha(&resolved).cloned();
        let sha = if sha.is_some() {
            sha
        } else {
            // Try to fetch the file to get its SHA.
            let url = self.contents_query_url(&resolved);
            match self
                .client
                .get_json_at::<GitHubContent>(&url, &resolved)
                .await
            {
                Ok(existing) => {
                    self.cache_sha(&resolved, &existing.sha);
                    Some(existing.sha)
                }
                Err(GitHubError::PathNotFound(_) | GitHubError::RepoNotFound) => None,
                Err(e) => return Err(ProviderError::from(e)),
            }
        };

        let file_name = resolved.rsplit('/').next().unwrap_or(&resolved);
        let message = if sha.is_some() {
            self.with_co_author(&commit_message::or_else(|| format!("Update {}", file_name)))
        } else {
            self.with_co_author(&commit_message::or_else(|| format!("Create {}", file_name)))
        };

        let update = GitHubContentUpdate {
            message,
            content: b64,
            sha,
            branch: Some(self.content_branch().to_string()),
            committer: self.content_committer(),
            author: self.content_author(),
        };

        let url = self.contents_mutation_url(&resolved);
        let mut body = serde_json::to_value(&update)
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        let result = self.client.put_json(&url, &body).await;

        // QA-GH-009: Structured error matching instead of string parsing
        let resp = match result {
            Err(ref e)
                if matches!(
                    self.write_mode,
                    GitHubWriteMode::DirectWriteProtected { .. }
                ) =>
            {
                let is_protected_rejection = matches!(
                    e,
                    GitHubError::ProtectedBranch(_)
                        | GitHubError::InsufficientPermissions(_)
                        | GitHubError::RequiredPullRequest
                        | GitHubError::ApiError {
                            status: 403 | 422,
                            ..
                        }
                );
                if is_protected_rejection {
                    log::info!("GitHub: direct push rejected on protected branch: falling back to working branch");
                    // One fresh tip of the base, read now, for the
                    // classification and the preparation alike (S3b): the
                    // base can have moved since connect, and a branch
                    // compared with one tip and prepared from another would
                    // take the write onto an older tree.
                    let base_sha = self
                        .client
                        .get_json::<GitHubBranch>(&self.branch_api_url(self.active_branch()))
                        .await
                        .map_err(ProviderError::from)?
                        .commit
                        .sha;
                    // The branch the walk names: a pending one as it is, an
                    // empty one moved up to the base, a missing one created
                    // from it; never a merged one's stale tip (Q1, Q4).
                    let workflow_branch =
                        self.prepare_working_branch(&base_sha)
                            .await
                            .map_err(|e2| match e2 {
                                // Every name merged: the refusal as it is (C1).
                                refusal @ ProviderError::InvalidConfig(_) => refusal,
                                e2 => crate::providers::keep_timeout(e2, |e2| {
                                    ProviderError::TransferFailed(format!(
                                        "Cannot prepare the working branch: {e2}"
                                    ))
                                }),
                            })?;
                    // CodeRabbit 4574777433 (X4): everything in the body that
                    // came from the protected branch's state is read again on
                    // the branch it now goes to, which can hold pending work
                    // another client made: the file's SHA there decides
                    // between a create and an update, for the request and for
                    // its commit message. Nothing is written yet, so a failed
                    // lookup fails the upload alone.
                    let destination_url = self
                        .contents_query_url_on(&resolved, &urlencoding::encode(&workflow_branch));
                    let destination_sha = match self
                        .client
                        .get_json_at::<GitHubContent>(&destination_url, &resolved)
                        .await
                    {
                        Ok(existing) => Some(existing.sha),
                        Err(GitHubError::PathNotFound(_) | GitHubError::RepoNotFound) => None,
                        Err(e) => return Err(ProviderError::from(e)),
                    };
                    let message = self.with_co_author(&commit_message::or_else(|| {
                        format!(
                            "{} {}",
                            if destination_sha.is_some() {
                                "Update"
                            } else {
                                "Create"
                            },
                            file_name
                        )
                    }));
                    // QA-GH-019: Mutate the existing body in-place: no clone of the
                    // large base64 content. `body` is already a serde_json::Value on the stack.
                    // The upload goes to the working branch by name; the
                    // session is still on the protected one while it waits.
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert("branch".to_string(), serde_json::json!(workflow_branch));
                        obj.insert("message".to_string(), serde_json::json!(message));
                        match destination_sha {
                            Some(sha) => obj.insert("sha".to_string(), serde_json::json!(sha)),
                            None => obj.remove("sha"),
                        };
                    }
                    // Until the answer proves the write was refused, it may
                    // have landed (S2 d, T4): only `proves_not_written`
                    // disarms the guard; a timeout, a lost or unreadable
                    // answer, a 5xx, or this future dropped while it waits
                    // leaves the session poisoned, as a landed write does.
                    let pending = PoisonUnlessRefused(Some(self.poison.clone()));
                    let written = match self.client.put_json(&url, &body).await {
                        Ok(written) => written,
                        Err(e) => {
                            if proves_not_written(&e) {
                                pending.refused();
                            }
                            return Err(ProviderError::from(e));
                        }
                    };
                    // Written: the session is on another branch from here,
                    // another tree than the one any plan of it was made
                    // against, so the switch poisons it in the same step (no
                    // await between): every later write of this session is
                    // refused, and the next connection starts on the working
                    // branch. Only an upload refused by its answer leaves the
                    // session wholly on the protected branch.
                    self.write_mode = GitHubWriteMode::BranchWorkflow {
                        branch: workflow_branch,
                    };
                    self.branch_anchor = None;
                    self.poison.store(true, std::sync::atomic::Ordering::SeqCst);
                    drop(pending);
                    written
                } else {
                    return Err(ProviderError::from(result.unwrap_err()));
                }
            }
            Err(e) => return Err(ProviderError::from(e)),
            Ok(v) => v,
        };

        // Update SHA cache with the new file's SHA.
        if let Some(content_obj) = resp.get("content") {
            if let Some(new_sha) = content_obj.get("sha").and_then(|s| s.as_str()) {
                self.cache_sha(&resolved, new_sha);
            }
        }

        if let Some(ref cb) = on_progress {
            cb(total, total);
        }

        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        if self.parse_virtual_path(&resolved).is_some() {
            return Err(ProviderError::NotSupported(
                "Creating GitHub releases via mkdir is not supported".to_string(),
            ));
        }
        // After the release path is answered, which is not the tree (Q2).
        self.refuse_stale_write().await?;

        if let GitHubWriteMode::ReadOnly { ref reason } = self.write_mode {
            return Err(ProviderError::PermissionDenied(reason.clone()));
        }

        // GitHub has no directory concept: create a `.gitkeep` placeholder.
        let gitkeep_path = format!("{}/.gitkeep", resolved);

        let update = GitHubContentUpdate {
            message: self.with_co_author(&commit_message::or_else(|| {
                format!("Create directory {}", resolved)
            })),
            content: String::new(), // empty file
            sha: None,
            branch: Some(self.content_branch().to_string()),
            committer: self.content_committer(),
            author: self.content_author(),
        };

        let url = self.contents_mutation_url(&gitkeep_path);
        let body = serde_json::to_value(&update)
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        self.client
            .put_json(&url, &body)
            .await
            .map_err(ProviderError::from)?;

        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        let resolved = self.resolve_path(path);
        if let Some(virtual_path) = self.parse_virtual_path(&resolved) {
            return match virtual_path {
                GitHubVirtualPath::ReleasesRoot => Err(ProviderError::NotSupported(
                    "Deleting the virtual releases root is not supported".to_string(),
                )),
                GitHubVirtualPath::ReleaseTag(tag) => {
                    delete_release(&mut self.client, &self.owner, &self.repo, &tag).await
                }
                GitHubVirtualPath::ReleaseAsset { tag, asset_name } => {
                    delete_release_asset(
                        &mut self.client,
                        &self.owner,
                        &self.repo,
                        &tag,
                        &asset_name,
                    )
                    .await
                }
            };
        }
        // A release (an asset, a tag) is not the session's tree: it was
        // dispatched above, and only a tree write is refused after a
        // fallback (Q2), as the client's own check allows it.
        self.refuse_stale_write().await?;

        if let GitHubWriteMode::ReadOnly { ref reason } = self.write_mode {
            return Err(ProviderError::PermissionDenied(reason.clone()));
        }

        // We need the SHA. Check cache first.
        let sha = if let Some(s) = self.get_cached_sha(&resolved) {
            s.clone()
        } else {
            let url = self.contents_query_url(&resolved);
            let content: GitHubContent = self
                .client
                .get_json_at(&url, &resolved)
                .await
                .map_err(ProviderError::from)?;
            self.cache_sha(&resolved, &content.sha);
            content.sha
        };

        let del = GitHubContentDelete {
            message: self.with_co_author(&commit_message::or_else(|| {
                format!(
                    "Delete {}",
                    resolved.rsplit('/').next().unwrap_or(&resolved)
                )
            })),
            sha,
            branch: Some(self.content_branch().to_string()),
            committer: self.content_committer(),
            author: self.content_author(),
        };

        let url = self.contents_mutation_url(&resolved);
        let body =
            serde_json::to_value(&del).map_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        self.client
            .delete_json(&url, &body)
            .await
            .map_err(ProviderError::from)?;

        // Remove from cache.
        self.sha_cache
            .remove(&(self.content_branch().to_string(), resolved));

        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        // The virtual paths are dispatched first: an asset is a file, and a
        // release is judged by its own assets before the release goes.
        let resolved = self.resolve_path(path);
        if let Some(virtual_path) = self.parse_virtual_path(&resolved) {
            return match virtual_path {
                GitHubVirtualPath::ReleasesRoot => Err(ProviderError::NotSupported(
                    "Deleting all releases in one operation is not supported".to_string(),
                )),
                GitHubVirtualPath::ReleaseTag(tag) => {
                    self.refuse_non_empty_dir(path).await?;
                    delete_release(&mut self.client, &self.owner, &self.repo, &tag).await
                }
                GitHubVirtualPath::ReleaseAsset { .. } => self.delete(path).await,
            };
        }
        // A release (an asset, a tag) is not the session's tree: it was
        // dispatched above, and only a tree write is refused after a
        // fallback (Q2), as the client's own check allows it.
        self.refuse_stale_write().await?;
        self.refuse_non_empty_dir(path).await?;

        // GitHub has no empty-dir concept; delete all contents recursively.
        self.rmdir_recursive(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        match self.parse_virtual_path(&resolved) {
            Some(GitHubVirtualPath::ReleasesRoot) => {
                return Err(ProviderError::NotSupported(
                    "Recursive deletion of all releases is not supported".to_string(),
                ));
            }
            // Deleting a release takes its assets with it: the release goes
            // whole, rather than being emptied and left behind.
            Some(GitHubVirtualPath::ReleaseTag(tag)) => {
                return delete_release(&mut self.client, &self.owner, &self.repo, &tag).await;
            }
            // An asset lists as itself: it is deleted, not walked.
            Some(GitHubVirtualPath::ReleaseAsset { .. }) => return self.delete(path).await,
            None => {}
        }
        // A release (an asset, a tag) is not the session's tree: it was
        // dispatched above, and only a tree write is refused after a
        // fallback (Q2), as the client's own check allows it.
        self.refuse_stale_write().await?;
        // Each child's path is built from a name the API gave: every one
        // must be inside the folder before any of them is deleted.
        let entries = crate::sync_core::listing_to_remove(&resolved, self.list(path).await?)?;
        for entry in entries {
            if entry.is_walkable_dir() {
                // Box the recursive future to avoid infinite type.
                Box::pin(self.rmdir_recursive(&entry.path)).await?;
            } else {
                self.delete(&entry.path).await?;
            }
        }
        Ok(())
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if self.parse_virtual_path(&self.resolve_path(from)).is_some()
            || self.parse_virtual_path(&self.resolve_path(to)).is_some()
        {
            return Err(ProviderError::NotSupported(
                "Renaming GitHub releases or release assets is not supported".to_string(),
            ));
        }
        // After the release paths are answered, which are not the tree (Q2).
        self.refuse_stale_write().await?;

        let resolved_to = self.resolve_path(to);
        if self.resolve_path(from) == resolved_to {
            return Ok(());
        }
        // The Contents API has no rename: download + upload + delete. The
        // upload refuses an existing path (422, AlreadyExists), but after the
        // download: look first, so a taken destination costs no transfer.
        super::refuse_occupied_destination(self, from, to).await?;
        let data = self.download_to_bytes(from).await?;

        // Upload to new location.
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &data);
        let update = GitHubContentUpdate {
            message: self.with_co_author(&format!(
                "Rename {} -> {}",
                from.rsplit('/').next().unwrap_or(from),
                to.rsplit('/').next().unwrap_or(to),
            )),
            content: b64,
            sha: None,
            branch: Some(self.content_branch().to_string()),
            committer: self.content_committer(),
            author: self.content_author(),
        };

        let url = self.contents_mutation_url(&resolved_to);
        let body = serde_json::to_value(&update)
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        self.client
            .put_json(&url, &body)
            .await
            .map_err(ProviderError::from)?;

        // Delete the original.
        self.delete(from).await?;

        Ok(())
    }

    /// No: the Contents API creates a file only where there is none, so a
    /// rename has no one-step replace, and the callers that need one refuse
    /// before they write anything (a staged temporary would be a commit).
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);

        if let Some(virtual_path) = self.parse_virtual_path(&resolved) {
            return match virtual_path {
                GitHubVirtualPath::ReleasesRoot => Ok(self.releases_entry()),
                GitHubVirtualPath::ReleaseTag(tag) => {
                    let release =
                        get_release_info(&mut self.client, &self.owner, &self.repo, &tag).await?;
                    Ok(release_to_entry(&release))
                }
                GitHubVirtualPath::ReleaseAsset { tag, asset_name } => {
                    let release =
                        get_release_info(&mut self.client, &self.owner, &self.repo, &tag).await?;
                    let asset = release
                        .assets
                        .iter()
                        .find(|asset| asset.name == asset_name)
                        .ok_or_else(|| {
                            ProviderError::NotFound(format!(
                                "Asset '{}' not found in release '{}'",
                                asset_name, tag
                            ))
                        })?;
                    Ok(asset_to_entry(asset, &tag))
                }
            };
        }

        let url = self.contents_query_url(&resolved);

        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Contents {
            File(Box<GitHubContent>),
            Directory(Vec<GitHubContent>),
        }
        let response: Contents = self
            .client
            .get_json_at(&url, &resolved)
            .await
            .map_err(ProviderError::from)?;
        let content = match response {
            Contents::File(content) => content,
            Contents::Directory(children) => {
                // The successful directory response proves the directory itself,
                // even when its children exceed the Contents listing cap.
                drop(children);
                let name = resolved
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/");
                return Ok(RemoteEntry::directory(
                    name.to_string(),
                    format!("/{resolved}"),
                ));
            }
        };

        self.cache_sha(&content.path, &content.sha);

        let mut entry = RemoteEntry {
            name: content.name.clone(),
            path: format!("/{}", content.path),
            is_dir: content.content_type == "dir",
            size: content.size.unwrap_or(0),
            modified: None,
            permissions: None,
            owner: self.account_name.clone(),
            group: None,
            is_symlink: content.content_type == "symlink",
            link_target: None,
            mime_type: None,
            metadata: {
                let mut m = HashMap::new();
                m.insert("sha".to_string(), content.sha.clone());
                m
            },
        };

        // Fetch last-commit date for this single entry
        self.enrich_entries_with_dates(std::slice::from_mut(&mut entry))
            .await;

        Ok(entry)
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
        // Lightweight: just hit /rate_limit which doesn't cost a rate-limit point.
        let _: serde_json::Value = self
            .client
            .get_json(&format!("{}/rate_limit", self.client.api_base()))
            .await
            .map_err(ProviderError::from)?;
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        let write_desc = match &self.write_mode {
            GitHubWriteMode::Unknown => "unknown",
            GitHubWriteMode::DirectWrite => "direct push",
            GitHubWriteMode::DirectWriteProtected { .. } => "direct push (bypass)",
            GitHubWriteMode::BranchWorkflow { .. } => "branch workflow (protected)",
            GitHubWriteMode::ReadOnly { .. } => "read-only",
        };

        let rl = self.client.rate_limit();
        let branch_info = match self.working_branch() {
            Some(working_branch) => format!(
                "Base: {} | Working: {}",
                self.active_branch(),
                working_branch,
            ),
            None => format!("Branch: {}", self.active_branch()),
        };

        Ok(format!(
            "GitHub {} | {} | {} | Private: {} | Size: {} KB | API: {}/{} remaining",
            self.repo_slug(),
            branch_info,
            write_desc,
            self.repo_private,
            self.repo_size.unwrap_or(0) / 1024,
            rl.remaining,
            rl.limit,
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
        let resolved = self.resolve_path(path);
        if let Some(GitHubVirtualPath::ReleaseAsset { .. }) = self.parse_virtual_path(&resolved) {
            let entry = self.stat(path).await?;
            if let Some(download_url) = entry.metadata.get("browser_download_url") {
                return Ok(ShareLinkResult {
                    url: download_url.clone(),
                    password: None,
                    expires_at: None,
                });
            }
        }
        // Return the html_url for the file on GitHub.
        Ok(ShareLinkResult {
            url: format!(
                "https://github.com/{}/{}/blob/{}/{}",
                self.owner,
                self.repo,
                self.content_branch(),
                resolved,
            ),
            password: None,
            expires_at: None,
        })
    }

    fn supports_checksum(&self) -> bool {
        true
    }

    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let entry = self.stat(path).await?;
        let mut map = HashMap::new();
        if let Some(sha) = entry.metadata.get("sha") {
            // GitHub uses its own SHA (git blob SHA), not a standard file hash.
            map.insert("git-sha1".to_string(), sha.clone());
        }
        Ok(map)
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }

        // Use Git Trees API with recursive flag: lists all files in repo
        let url = format!(
            "https://api.github.com/repos/{}/{}/git/trees/{}?recursive=1",
            self.owner,
            self.repo,
            // S3a: the tree the writers write, not the base.
            urlencoding::encode(self.content_branch())
        );

        #[derive(serde::Deserialize)]
        struct TreeResponse {
            tree: Vec<TreeItem>,
            /// The tree was too large for one answer: the search walks instead.
            #[serde(default)]
            truncated: bool,
        }
        #[derive(serde::Deserialize)]
        struct TreeItem {
            path: String,
            #[serde(rename = "type")]
            item_type: String,
            sha: String,
            size: Option<u64>,
        }

        let response: TreeResponse = self
            .client
            .get_json(&url)
            .await
            .map_err(ProviderError::from)?;

        if response.truncated {
            return crate::providers::find_by_walk(self, path, pattern).await;
        }

        // The tree covers the whole repository: keep what is under the folder.
        let under = match self.resolve_path(path) {
            folder if folder.is_empty() => String::new(),
            folder => format!("{folder}/"),
        };
        let entries = response
            .tree
            .into_iter()
            .filter(|item| item.path.starts_with(&under))
            .filter(|item| {
                // Match filename or path against pattern (glob or substring)
                let name = item.path.rsplit('/').next().unwrap_or(&item.path);
                crate::providers::matches_find_pattern(name, pattern)
                    || crate::providers::matches_find_pattern(&item.path, pattern)
            })
            .take(crate::providers::FIND_RESULT_LIMIT)
            .map(|item| {
                let name = item
                    .path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&item.path)
                    .to_string();
                RemoteEntry {
                    name,
                    path: format!("/{}", item.path),
                    is_dir: item.item_type == "tree",
                    size: item.size.unwrap_or(0),
                    modified: None,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: {
                        let mut m = HashMap::new();
                        m.insert("sha".to_string(), item.sha);
                        m
                    },
                }
            })
            .collect();

        Ok(entries)
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T09): intentionally NotSupported
        // by design on GitHub.
        //
        // The GitHub provider operates in three modes, none of which
        // expose a native chunked upload primitive:
        //
        //   - **Repo / Contents mode**: writes go through
        //     `PUT /repos/{owner}/{repo}/contents/{path}` which takes the
        //     entire file Base64-encoded inside the JSON request body.
        //     There is no documented chunked variant and the endpoint
        //     hard-caps payloads at 100 MiB. The contents API trades
        //     parallelism for atomic commit semantics by design.
        //   - **Release Assets mode**: writes go through
        //     `POST https://uploads.github.com/repos/{owner}/{repo}/releases/{id}/assets`
        //     as a single-shot binary POST against `uploads.github.com`.
        //     The asset upload endpoint requires `Content-Type: application/octet-stream`
        //     and a precomputed `Content-Length`; no resumable session
        //     URL is exposed.
        //   - **GitHub Pages mode**: a virtual path layer over Repo
        //     mode, inheriting the same contents-API constraints.
        //
        // A fake-multipart wrapper would either buffer the whole
        // Base64-encoded blob (defeats streaming, doubles RAM via
        // Base64 overhead) or serialise per-chunk PUTs against the
        // same JSON body (impossible: contents API is non-resumable).
        // We leave `supports_multipart=false` and let the runner pick
        // the legacy single-stream path with provider-side commit
        // semantics intact.
        super::TransferOptimizationHints::default()
    }
}

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config("o/r", Some("main"), None))
                .unwrap(),
        )
        .unwrap();
        provider.current_path = "opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::GitHub,
            "opened",
            |path| provider.resolve_path(path),
        );
    }

    /// A1, point 1, as one group: what `connect` decides for a protected
    /// branch, from the API's comparison of this account's working branch
    /// with it; and the fallback's handling of a working branch left behind.
    mod start_on_existing_working_branch {
        use super::super::*;
        use std::sync::{Arc, Mutex};

        /// A GitHub API that answers the comparison with `compare` (a status
        /// and a body), refuses direct pushes to `main`, accepts the working
        /// branch, and logs every write with its body.
        async fn api(
            compare: (u16, serde_json::Value),
        ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
            let log = Arc::new(Mutex::new(Vec::new()));
            let seen = log.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                    let (seen, compare) = (seen.clone(), compare.clone());
                    async move {
                        use axum::response::IntoResponse;
                        let path = uri.path().to_string();
                        let reply = |status: u16, json: serde_json::Value| {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                axum::Json(json),
                            )
                                .into_response()
                        };
                        if method != axum::http::Method::GET {
                            seen.lock().unwrap().push(format!("{method} {path} {body}"));
                        }
                        if path.contains("/compare/") {
                            return reply(compare.0, compare.1);
                        }
                        // The listing names the branch whenever the
                        // comparison does not say it is missing.
                        if let Some((_, prefix)) = path.split_once("/git/matching-refs/heads/") {
                            let refs = if compare.0 == 404 {
                                serde_json::json!([])
                            } else {
                                serde_json::json!([{"ref": format!("refs/heads/{prefix}")}])
                            };
                            return reply(200, refs);
                        }
                        if method == axum::http::Method::GET && path.ends_with("/pulls") {
                            return reply(200, serde_json::json!([]));
                        }
                        if path.contains("/branches/") {
                            return reply(
                                200,
                                serde_json::json!({
                                    "name": "aeroftp/aeroftp/main", "protected": false,
                                    "commit": {"sha": "fedcba9876543210fedcba9876543210fedcba98"}
                                }),
                            );
                        }
                        if method == axum::http::Method::PUT && body.contains("\"branch\":\"main\"")
                        {
                            return reply(
                                403,
                                serde_json::json!({"message": "Protected branch update failed"}),
                            );
                        }
                        if method == axum::http::Method::PUT || method == axum::http::Method::PATCH
                        {
                            return reply(200, serde_json::json!({"content": {"sha": "abc123"}}));
                        }
                        reply(404, serde_json::json!({"message": "Not Found"}))
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("http://{addr}"), log, server)
        }

        /// One branch as [`api_per_branch`] serves it.
        #[derive(Clone)]
        struct Branch {
            ahead: u64,
            behind: u64,
            tip: &'static str,
            /// `(merged, head sha)` of each pull request from it into `main`.
            pulls: Vec<(bool, &'static str)>,
        }

        /// A GitHub API that answers each branch by name (`branches`; any
        /// other is a 404), `pulls_status` for the pull-request lookup,
        /// refuses direct pushes to `main` and logs every write.
        async fn api_per_branch(
            branches: Vec<(String, Branch)>,
            pulls_status: u16,
        ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
            api_per_branch_with(branches, pulls_status, false).await
        }

        /// [`api_per_branch`], also serving what `connect` reads (the user
        /// `alice`, the repository `o/r` with push, `main` protected) and a
        /// root listing; with `bypass`, a direct write to `main` succeeds.
        async fn api_per_branch_with(
            branches: Vec<(String, Branch)>,
            pulls_status: u16,
            bypass: bool,
        ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
            let log = Arc::new(Mutex::new(Vec::new()));
            let seen = log.clone();
            let branches = Arc::new(branches);
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                    let (seen, branches) = (seen.clone(), branches.clone());
                    async move {
                        use axum::response::IntoResponse;
                        let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                        let query =
                            urlencoding::decode(uri.query().unwrap_or("")).unwrap().into_owned();
                        let reply = |status: u16, json: serde_json::Value| {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                axum::Json(json),
                            )
                                .into_response()
                        };
                        if method != axum::http::Method::GET {
                            seen.lock().unwrap().push(format!("{method} {path} {body}"));
                        }
                        let named = |name: &str| {
                            branches
                                .iter()
                                .find(|(branch, _)| branch == name)
                                .map(|(_, b)| b.clone())
                        };
                        let not_found = serde_json::json!({"message": "Not Found"});
                        if method == axum::http::Method::GET {
                            if path.ends_with("/user") {
                                return reply(
                                    200,
                                    serde_json::json!({"id": 123, "login": "alice", "email": null, "name": "Same Name"}),
                                );
                            }
                            if path.ends_with("/repos/o/r") {
                                return reply(
                                    200,
                                    serde_json::json!({
                                        "id": 456, "full_name": "o/r", "private": false, "default_branch": "main",
                                        "size": 1, "permissions": {"push": true, "pull": true, "admin": false}
                                    }),
                                );
                            }
                            if path.ends_with("/branches/main") {
                                return reply(
                                    200,
                                    serde_json::json!({
                                        "name": "main", "protected": true,
                                        "commit": {"sha": "0123456789abcdef0123456789abcdef01234567"}
                                    }),
                                );
                            }
                            // The root listing only: a file's own lookup (an
                            // upload's existence check) stays a 404.
                            if path.ends_with("/contents") || path.ends_with("/contents/") {
                                return reply(200, serde_json::json!([]));
                            }
                        }
                        if let Some((_, prefix)) = path.split_once("/git/matching-refs/heads/") {
                            let refs: Vec<_> = branches
                                .iter()
                                .filter(|(name, _)| name.starts_with(prefix))
                                .map(|(name, _)| serde_json::json!({"ref": format!("refs/heads/{name}")}))
                                .collect();
                            return reply(200, serde_json::json!(refs));
                        }
                        // Against `main` or its head SHA alike (the fallback's
                        // fast-forward check compares with the SHA).
                        if let Some((_, head)) = path
                            .split_once("/compare/")
                            .and_then(|(_, range)| range.split_once("..."))
                        {
                            return match named(head) {
                                Some(b) => reply(
                                    200,
                                    serde_json::json!({"ahead_by": b.ahead, "behind_by": b.behind}),
                                ),
                                None => reply(404, not_found),
                            };
                        }
                        if method == axum::http::Method::GET && path.ends_with("/pulls") {
                            if pulls_status != 200 {
                                return reply(pulls_status, serde_json::json!({"message": "x"}));
                            }
                            let head = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("head=o:"))
                                .unwrap_or("");
                            // 100 to a page, as the lookup asks (S2 a).
                            let page: usize = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("page="))
                                .and_then(|p| p.parse().ok())
                                .unwrap_or(1);
                            let pulls: Vec<_> = named(head)
                                .map(|b| b.pulls)
                                .unwrap_or_default()
                                .into_iter()
                                .enumerate()
                                .skip((page - 1) * 100)
                                .take(100)
                                .map(|(n, (merged, sha))| {
                                    serde_json::json!({
                                        "number": n + 1, "title": "t",
                                        "state": if merged { "closed" } else { "open" },
                                        "html_url": "u", "created_at": "c", "mergeable": null,
                                        "merged_at": if merged { serde_json::json!("2026-11-01T00:00:00Z") } else { serde_json::Value::Null },
                                        "head": {"ref": head, "sha": sha},
                                        "base": {"ref": "main", "sha": "b"},
                                        "user": {"login": "alice", "email": null, "name": null},
                                    })
                                })
                                .collect();
                            return reply(200, serde_json::json!(pulls));
                        }
                        if let Some((_, name)) = path.split_once("/branches/") {
                            return match named(name) {
                                Some(b) => reply(
                                    200,
                                    serde_json::json!({
                                        "name": name, "protected": false,
                                        "commit": {"sha": b.tip}
                                    }),
                                ),
                                None => reply(404, not_found),
                            };
                        }
                        if !bypass
                            && method == axum::http::Method::PUT
                            && body.contains("\"branch\":\"main\"")
                        {
                            return reply(
                                403,
                                serde_json::json!({"message": "Protected branch update failed"}),
                            );
                        }
                        if method == axum::http::Method::POST && path.ends_with("/git/refs") {
                            return reply(201, serde_json::json!({"ref": "r"}));
                        }
                        if method == axum::http::Method::PUT || method == axum::http::Method::PATCH
                        {
                            return reply(200, serde_json::json!({"content": {"sha": "abc123"}}));
                        }
                        reply(404, not_found)
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("http://{addr}"), log, server)
        }

        const TIP: &str = "1111111111111111111111111111111111111111";

        /// Q1, Q4: a working branch squash-merged and kept, then `main`
        /// moved on (ahead AND behind; its merged pull request's head is the
        /// tip). The session stays on `main`, and a refused write goes to a
        /// fresh branch (`-2`) created from `main`, never onto the stale tip.
        #[tokio::test]
        async fn a_squash_merged_kept_branch_is_not_adopted_and_a_write_takes_the_next_name() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let merged = Branch {
                ahead: 3,
                behind: 2,
                tip: TIP,
                pulls: vec![(true, TIP)],
            };
            let (origin, log, server) = api_per_branch(vec![(own.clone(), merged)], 200).await;
            let mut provider = GitHubProvider::protected_for_test(origin);
            provider.start_on_existing_working_branch().await.unwrap();
            assert_eq!(provider.working_branch(), None);
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.txt");
            std::fs::write(&file, b"a").unwrap();
            provider
                .upload(file.to_str().unwrap(), "/a.txt", None)
                .await
                .unwrap();
            let fresh = format!("{own}-2");
            let writes = log.lock().unwrap().clone();
            assert!(
                writes.iter().any(|w| w.starts_with("POST ")
                    && w.contains("/git/refs")
                    && w.contains(&format!("refs/heads/{fresh}"))
                    && w.contains("0123456789abcdef0123456789abcdef01234567")),
                "the fresh branch is made from main: {writes:?}"
            );
            assert!(
                writes.iter().any(
                    |w| w.starts_with("PUT ") && w.contains(&format!("\"branch\":\"{fresh}\""))
                ),
                "{writes:?}"
            );
            assert!(
                !writes
                    .iter()
                    .any(|w| w.contains(&format!("\"branch\":\"{own}\""))),
                "nothing on the merged branch: {writes:?}"
            );
            server.abort();
        }

        /// Q1, Q4: pending work on a diverged branch is adopted: a commit
        /// after its merged pull request (head is not the tip), no pull
        /// request at all while `main` moved on, an open pull request. And
        /// the walk goes past a merged branch to a pending `-2`.
        #[tokio::test]
        async fn pending_work_on_a_diverged_branch_is_adopted() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            for pulls in [
                vec![(true, "2222222222222222222222222222222222222222")],
                vec![],
                vec![(false, TIP)],
            ] {
                let pending = Branch {
                    ahead: 3,
                    behind: 2,
                    tip: TIP,
                    pulls: pulls.clone(),
                };
                let (origin, _log, server) =
                    api_per_branch(vec![(own.clone(), pending)], 200).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                provider.start_on_existing_working_branch().await.unwrap();
                assert_eq!(provider.working_branch(), Some(own.as_str()), "{pulls:?}");
                server.abort();
            }
            let merged = Branch {
                ahead: 3,
                behind: 2,
                tip: TIP,
                pulls: vec![(true, TIP)],
            };
            let pending = Branch {
                ahead: 1,
                behind: 0,
                tip: TIP,
                pulls: vec![],
            };
            let fresh = format!("{own}-2");
            let (origin, _log, server) =
                api_per_branch(vec![(own.clone(), merged), (fresh.clone(), pending)], 200).await;
            let mut provider = GitHubProvider::protected_for_test(origin);
            provider.start_on_existing_working_branch().await.unwrap();
            assert_eq!(provider.working_branch(), Some(fresh.as_str()));
            server.abort();
        }

        /// B: the merged original was deleted on GitHub and `-2` holds
        /// pending work: connect adopts `-2`, and a refused write of a
        /// session that did not adopt it goes there too, never to a fresh
        /// original. Deleted original, merged `-2`, pending `-3`: `-3`.
        #[tokio::test]
        async fn pending_work_behind_a_deleted_or_merged_candidate_is_found() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let pending = Branch {
                ahead: 1,
                behind: 0,
                tip: TIP,
                pulls: vec![],
            };
            let merged = Branch {
                ahead: 3,
                behind: 2,
                tip: TIP,
                pulls: vec![(true, TIP)],
            };
            let second = format!("{own}-2");
            let third = format!("{own}-3");
            for (branches, expected) in [
                (vec![(second.clone(), pending.clone())], second.clone()),
                (
                    vec![
                        (second.clone(), merged.clone()),
                        (third.clone(), pending.clone()),
                    ],
                    third.clone(),
                ),
            ] {
                let (origin, _log, server) = api_per_branch(branches.clone(), 200).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                provider.start_on_existing_working_branch().await.unwrap();
                assert_eq!(provider.working_branch(), Some(expected.as_str()));
                server.abort();

                let (origin, log, server) = api_per_branch(branches, 200).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("a.txt");
                std::fs::write(&file, b"a").unwrap();
                provider
                    .upload(file.to_str().unwrap(), "/a.txt", None)
                    .await
                    .unwrap();
                let writes = log.lock().unwrap().clone();
                assert!(
                    writes.iter().any(|w| w.starts_with("PUT ")
                        && w.contains(&format!("\"branch\":\"{expected}\""))),
                    "{writes:?}"
                );
                assert!(
                    !writes
                        .iter()
                        .any(|w| w.starts_with("POST ") && w.contains("/git/refs")),
                    "no branch is created: {writes:?}"
                );
                server.abort();
            }
        }

        /// C1, D3: nine merged candidates. The real `connect` succeeds on the
        /// protected branch, which reads through the provider; a refused
        /// write that needs a new working branch is refused with the clear
        /// error, nothing written; a user who may write the protected
        /// branch (bypass) writes there and never needs a name.
        #[tokio::test]
        async fn nine_merged_candidates_fail_only_the_write_that_needs_a_new_branch() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let merged = Branch {
                ahead: 3,
                behind: 2,
                tip: TIP,
                pulls: vec![(true, TIP)],
            };
            let branches: Vec<_> = (1..=WORKING_BRANCH_CANDIDATES)
                .map(|n| {
                    let name = if n == 1 {
                        own.clone()
                    } else {
                        format!("{own}-{n}")
                    };
                    (name, merged.clone())
                })
                .collect();
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.txt");
            std::fs::write(&file, b"a").unwrap();
            for bypass in [false, true] {
                let (origin, log, server) =
                    api_per_branch_with(branches.clone(), 200, bypass).await;
                let mut extra = HashMap::new();
                extra.insert("branch".to_string(), "main".to_string());
                let config = ProviderConfig {
                    name: "repo".to_string(),
                    provider_type: ProviderType::GitHub,
                    host: "o/r".to_string(),
                    port: Some(443),
                    username: None,
                    password: Some("token".to_string()),
                    initial_path: Some("/".to_string()),
                    extra,
                };
                let mut provider =
                    GitHubProvider::new(GitHubConfig::from_provider_config(&config).unwrap())
                        .unwrap();
                provider.client.api_origin_override = Some(origin);
                provider.connect().await.expect("connect succeeds");
                assert_eq!(provider.working_branch(), None);
                provider
                    .list("/")
                    .await
                    .expect("the protected branch reads");
                let outcome = provider
                    .upload(file.to_str().unwrap(), "/a.txt", None)
                    .await;
                let writes = log.lock().unwrap().clone();
                assert!(
                    !writes
                        .iter()
                        .any(|w| w.starts_with("POST ") && w.contains("/git/refs")),
                    "no working branch is made: {writes:?}"
                );
                if bypass {
                    outcome.expect("the bypass write lands on main");
                    assert!(
                        writes
                            .iter()
                            .any(|w| w.starts_with("PUT ") && w.contains("\"branch\":\"main\"")),
                        "{writes:?}"
                    );
                } else {
                    assert!(
                        matches!(&outcome, Err(ProviderError::InvalidConfig(m)) if m.contains("were all")),
                        "{outcome:?}"
                    );
                    assert!(
                        !writes
                            .iter()
                            .any(|w| w.starts_with("PUT ") && w.contains(&own)),
                        "nothing on a merged branch: {writes:?}"
                    );
                }
                server.abort();
            }
        }

        /// Q1, Q4: a pull-request lookup that fails fails the connect, never
        /// a guess.
        #[tokio::test]
        async fn a_failed_pull_request_lookup_fails_the_connect() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let diverged = Branch {
                ahead: 3,
                behind: 2,
                tip: TIP,
                pulls: vec![],
            };
            let (origin, _log, server) = api_per_branch(vec![(own, diverged)], 500).await;
            let mut provider = GitHubProvider::protected_for_test(origin);
            assert!(provider.start_on_existing_working_branch().await.is_err());
            assert_eq!(provider.working_branch(), None);
            server.abort();
        }

        fn compared(ahead_by: u64, behind_by: u64) -> (u16, serde_json::Value) {
            (
                200,
                serde_json::json!({"ahead_by": ahead_by, "behind_by": behind_by, "status": "x"}),
            )
        }

        /// The working branch has commits `main` does not: the session starts
        /// on it, so its listing, its target identity and its writes are that
        /// branch's from the first request.
        #[tokio::test]
        async fn a_working_branch_ahead_is_where_the_session_starts() {
            let (origin, _log, server) = api(compared(2, 0)).await;
            let mut provider = GitHubProvider::protected_for_test(origin);
            let identity_before = provider.sync_namespace_identity();
            provider.start_on_existing_working_branch().await.unwrap();
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            assert_eq!(provider.working_branch(), Some(own.as_str()));
            assert_ne!(provider.sync_namespace_identity(), identity_before);
            server.abort();
        }

        /// R2: merged and not deleted, the working branch is behind `main`
        /// and holds an older tree: the session stays on `main`. A 404 (no
        /// working branch) does the same.
        #[tokio::test]
        async fn a_merged_or_missing_working_branch_keeps_the_protected_branch() {
            for answer in [
                compared(0, 3),
                compared(0, 0),
                (404, serde_json::json!({"message": "Not Found"})),
            ] {
                let (origin, _log, server) = api(answer).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                provider.start_on_existing_working_branch().await.unwrap();
                assert_eq!(provider.working_branch(), None);
                server.abort();
            }
        }

        /// Any other answer is not "absent": the connect fails rather than
        /// guess which branch the session is on.
        #[tokio::test]
        async fn another_answer_fails_the_connect() {
            for status in [500, 403, 401] {
                let (origin, _log, server) =
                    api((status, serde_json::json!({"message": "answer"}))).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                assert!(
                    provider.start_on_existing_working_branch().await.is_err(),
                    "{status}"
                );
                assert_eq!(provider.working_branch(), None);
                server.abort();
            }
        }

        /// R2, the fallback: a working branch left behind `main` is moved up
        /// to `main`'s tip with a plain update (no force) before the write,
        /// so the write never lands on the older tree. One ahead keeps its
        /// commits and gets no update.
        #[tokio::test]
        async fn the_fallback_fast_forwards_a_working_branch_left_behind() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.txt");
            std::fs::write(&file, b"a").unwrap();
            for (answer, moved) in [(compared(0, 2), true), (compared(1, 2), false)] {
                let (origin, log, server) = api(answer).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                provider
                    .upload(file.to_str().unwrap(), "/a.txt", None)
                    .await
                    .unwrap();
                let writes = log.lock().unwrap().clone();
                let patch = writes
                    .iter()
                    .position(|w| w.starts_with("PATCH ") && w.contains("/git/refs/heads/"));
                let written = writes
                    .iter()
                    .position(|w| {
                        w.starts_with("PUT ")
                            && w.contains(&GitHubProvider::workflow_branch_name("alice", "main"))
                    })
                    .expect("the write to the working branch");
                if moved {
                    let patch = patch.expect("the working branch is fast-forwarded");
                    assert!(patch < written, "{writes:?}");
                    assert!(writes[patch].contains("\"force\":false"), "{writes:?}");
                    // The base's tip read at the write (S3b), which this API
                    // serves for every branch.
                    assert!(
                        writes[patch].contains("fedcba9876543210fedcba9876543210fedcba98"),
                        "{writes:?}"
                    );
                } else {
                    assert_eq!(patch, None, "{writes:?}");
                }
                server.abort();
            }
        }

        /// S3b: the base moved after connect (T1 then, T2 now). The fallback
        /// reads the tip at the write and uses it for the classification and
        /// the preparation alike: a working branch level with T1 but behind
        /// T2 is fast-forwarded to T2 before the write, a missing one is
        /// created from T2. Never from the tip read at connect.
        #[tokio::test]
        async fn the_fallback_prepares_its_branch_from_the_base_tip_at_the_write() {
            const T1: &str = "0123456789abcdef0123456789abcdef01234567";
            const T2: &str = "2222222222222222222222222222222222222222";
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            for exists in [true, false] {
                let log = Arc::new(Mutex::new(Vec::<String>::new()));
                let seen = log.clone();
                let own_name = own.clone();
                let app = axum::Router::new().fallback(axum::routing::any(
                    move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                        let (seen, own) = (seen.clone(), own_name.clone());
                        async move {
                            use axum::response::IntoResponse;
                            let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                            let reply = |status: u16, json: serde_json::Value| {
                                (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(json))
                                    .into_response()
                            };
                            if method != axum::http::Method::GET {
                                seen.lock().unwrap().push(format!("{method} {path} {body}"));
                            }
                            if path.ends_with("/branches/main") {
                                return reply(200, serde_json::json!({
                                    "name": "main", "protected": true, "commit": {"sha": T2}
                                }));
                            }
                            if let Some((_, matching)) = path.split_once("/git/matching-refs/heads/") {
                                let refs = if exists {
                                    serde_json::json!([{"ref": format!("refs/heads/{matching}")}])
                                } else {
                                    serde_json::json!([])
                                };
                                return reply(200, refs);
                            }
                            if path.ends_with(&format!("/branches/{own}")) {
                                return if exists {
                                    reply(200, serde_json::json!({
                                        "name": own, "protected": false, "commit": {"sha": T1}
                                    }))
                                } else {
                                    reply(404, serde_json::json!({"message": "Branch not found"}))
                                };
                            }
                            // Level with T1, one behind T2 (or the name `main`).
                            if let Some((_, range)) = path.split_once("/compare/") {
                                let base = range.split_once("...").map(|(b, _)| b).unwrap_or("");
                                if !exists {
                                    return reply(404, serde_json::json!({"message": "Not Found"}));
                                }
                                let behind = u64::from(base != T1);
                                return reply(200, serde_json::json!({"ahead_by": 0, "behind_by": behind}));
                            }
                            if method == axum::http::Method::PUT && body.contains("\"branch\":\"main\"") {
                                return reply(403, serde_json::json!({"message": "Protected branch update failed"}));
                            }
                            if method == axum::http::Method::POST && path.ends_with("/git/refs") {
                                return reply(201, serde_json::json!({"ref": "r"}));
                            }
                            if method == axum::http::Method::PUT || method == axum::http::Method::PATCH {
                                return reply(200, serde_json::json!({"content": {"sha": "abc123"}}));
                            }
                            reply(404, serde_json::json!({"message": "Not Found"}))
                        }
                    },
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("a.txt");
                std::fs::write(&file, b"a").unwrap();
                provider
                    .upload(file.to_str().unwrap(), "/a.txt", None)
                    .await
                    .unwrap();
                let writes = log.lock().unwrap().clone();
                let written = writes
                    .iter()
                    .position(|w| {
                        w.starts_with("PUT ") && w.contains(&format!("\"branch\":\"{own}\""))
                    })
                    .expect("the write to the working branch");
                let prepared = writes
                    .iter()
                    .position(|w| {
                        if exists {
                            w.starts_with("PATCH ") && w.contains(&format!("/git/refs/heads/{own}"))
                        } else {
                            w.starts_with("POST ") && w.contains("/git/refs")
                        }
                    })
                    .unwrap_or_else(|| {
                        panic!("exists={exists}: the branch is prepared: {writes:?}")
                    });
                assert!(prepared < written, "{writes:?}");
                assert!(writes[prepared].contains(T2), "exists={exists}: {writes:?}");
                assert!(
                    !writes.iter().any(|w| w.contains(T1)),
                    "exists={exists}: {writes:?}"
                );
                server.abort();
            }
        }

        /// The S2 API: `main` protected at its tip; the working branch `own`
        /// (when `exists`) at `TIP`, `ahead`/`behind` of `main`, with one
        /// pull request merged at `TIP` when `merged_at_tip`; the PUT to
        /// `own` answered with `put_own` (status, raw body); every write
        /// logged.
        async fn scripted(
            own: String,
            exists: bool,
            (ahead, behind): (u64, u64),
            merged_at_tip: bool,
            put_own: (u16, &'static str),
        ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
            let log = Arc::new(Mutex::new(Vec::new()));
            let seen = log.clone();
            let own_puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                    let (seen, own, own_puts) = (seen.clone(), own.clone(), own_puts.clone());
                    async move {
                        use axum::response::IntoResponse;
                        let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                        let raw = |status: u16, body: String| {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                body,
                            )
                                .into_response()
                        };
                        let reply =
                            |status: u16, json: serde_json::Value| raw(status, json.to_string());
                        if method != axum::http::Method::GET {
                            seen.lock().unwrap().push(format!("{method} {path} {body}"));
                        }
                        let not_found = serde_json::json!({"message": "Not Found"});
                        if path.ends_with("/branches/main") {
                            return reply(
                                200,
                                serde_json::json!({
                                    "name": "main", "protected": true,
                                    "commit": {"sha": "0123456789abcdef0123456789abcdef01234567"}
                                }),
                            );
                        }
                        if path.contains("/git/matching-refs/heads/") {
                            let refs = if exists {
                                serde_json::json!([{"ref": format!("refs/heads/{own}")}])
                            } else {
                                serde_json::json!([])
                            };
                            return reply(200, refs);
                        }
                        if path.ends_with(&format!("/branches/{own}")) {
                            return if exists {
                                reply(
                                    200,
                                    serde_json::json!({
                                        "name": own, "protected": false, "commit": {"sha": TIP}
                                    }),
                                )
                            } else {
                                reply(404, not_found)
                            };
                        }
                        if path.contains("/compare/") {
                            return if exists {
                                reply(
                                    200,
                                    serde_json::json!({"ahead_by": ahead, "behind_by": behind, "base_commit": {"sha": "base"}}),
                                )
                            } else {
                                reply(404, not_found)
                            };
                        }
                        if method == axum::http::Method::GET && path.ends_with("/pulls") {
                            let pulls = if merged_at_tip {
                                serde_json::json!([{
                                    "number": 1, "title": "t", "state": "closed",
                                    "html_url": "u", "created_at": "c", "mergeable": null,
                                    "merged_at": "2026-11-01T00:00:00Z",
                                    "head": {"ref": own, "sha": TIP},
                                    "base": {"ref": "main", "sha": "b"},
                                    "user": {"login": "alice", "email": null, "name": null},
                                }])
                            } else {
                                serde_json::json!([])
                            };
                            return reply(200, pulls);
                        }
                        if method == axum::http::Method::PUT && body.contains("\"branch\":\"main\"")
                        {
                            return reply(
                                403,
                                serde_json::json!({"message": "Protected branch update failed"}),
                            );
                        }
                        if method == axum::http::Method::PUT
                            && body.contains(&format!("\"branch\":\"{own}\""))
                        {
                            if put_own.1 == "502_THEN_422" {
                                // The first attempt answers 502 (it may have
                                // landed); a later one finds the file there.
                                let n = own_puts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                return if n == 0 {
                                    raw(502, r#"{"message": "Bad gateway"}"#.to_string())
                                } else {
                                    raw(
                                        422,
                                        r#"{"message": "\"sha\" wasn't supplied"}"#.to_string(),
                                    )
                                };
                            }
                            if put_own.1 == "STALL" {
                                // The answer starts, then its body never ends.
                                use futures_util::StreamExt as _;
                                let first = futures_util::stream::once(async {
                                    Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                                        b"{\"content\":",
                                    ))
                                });
                                return (
                                    axum::http::StatusCode::OK,
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    axum::body::Body::from_stream(
                                        first.chain(futures_util::stream::pending()),
                                    ),
                                )
                                    .into_response();
                            }
                            return raw(put_own.0, put_own.1.to_string());
                        }
                        if method == axum::http::Method::POST && path.ends_with("/git/refs") {
                            return reply(201, serde_json::json!({"ref": "r"}));
                        }
                        if method == axum::http::Method::PATCH {
                            return reply(200, serde_json::json!({"ref": "r"}));
                        }
                        reply(404, not_found)
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("http://{addr}"), log, server)
        }

        const WRITTEN: &str = r#"{"content": {"sha": "abc123"}}"#;

        fn a_file() -> (tempfile::TempDir, String) {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.txt");
            std::fs::write(&file, b"a").unwrap();
            let path = file.to_str().unwrap().to_string();
            (dir, path)
        }

        /// S2 (b): a working branch adopted at connect, then merged (its pull
        /// request merged at its tip) or deleted while the session stays
        /// open: the next write is refused before any request writes, and
        /// the session is poisoned. Still pending, the write goes on.
        #[tokio::test]
        async fn a_working_branch_merged_or_deleted_while_the_session_is_open_refuses_the_next_write(
        ) {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let (_dir, file) = a_file();
            for (case, exists, compare, merged, refused) in [
                ("merged", true, (3, 2), true, true),
                ("deleted", false, (0, 0), false, true),
                // CodeRabbit 4573911759: merged with a merge commit, it has
                // nothing ahead and is behind: an older tree, refused. Level
                // with its base (just prepared), it is written.
                ("merged with a merge commit", true, (0, 1), false, true),
                ("level with its base", true, (0, 0), false, false),
                ("pending", true, (1, 0), false, false),
            ] {
                let (origin, log, server) =
                    scripted(own.clone(), exists, compare, merged, (200, WRITTEN)).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                provider.write_mode = GitHubWriteMode::BranchWorkflow {
                    branch: own.clone(),
                };
                let answer = provider.upload(&file, "/a.txt", None).await;
                let writes = log.lock().unwrap().clone();
                if refused {
                    assert!(
                        matches!(answer, Err(ProviderError::TargetChanged)),
                        "{case}: {answer:?}"
                    );
                    assert!(writes.is_empty(), "{case}: {writes:?}");
                    assert!(provider.refuse_when_poisoned().is_err(), "{case}: poisoned");
                    // And the next write sends nothing at all.
                    assert!(provider.upload(&file, "/b.txt", None).await.is_err());
                    assert!(log.lock().unwrap().is_empty(), "{case}");
                } else {
                    answer.unwrap();
                    assert!(
                        writes
                            .iter()
                            .any(|w| w.starts_with("PUT ") && w.contains(&own)),
                        "{case}: {writes:?}"
                    );
                }
                server.abort();
            }
        }

        /// S2 (b), the bound: N writes in a row on an unchanged pending
        /// branch cost N PUTs and ONE classification (one comparison), not N.
        /// A merge between two writes farther apart than the window is
        /// refused at the next write; one inside the window is refused at the
        /// latest by the first write after the window. A failed write forces
        /// the next check.
        #[tokio::test]
        async fn the_working_branch_check_costs_one_classification_per_window() {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let merged = Arc::new(AtomicBool::new(false));
            let fail_put = Arc::new(AtomicBool::new(false));
            let (compares, puts) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let state = (
                merged.clone(),
                fail_put.clone(),
                compares.clone(),
                puts.clone(),
                own.clone(),
            );
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let (merged, fail_put, compares, puts, own) = state.clone();
                    async move {
                        use axum::response::IntoResponse;
                        let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                        let reply = |status: u16, json: serde_json::Value| {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                axum::Json(json),
                            )
                                .into_response()
                        };
                        let merged = merged.load(SeqCst);
                        if path.contains("/compare/") {
                            compares.fetch_add(1, SeqCst);
                            let (ahead, behind) = if merged { (3, 2) } else { (1, 0) };
                            return reply(
                                200,
                                serde_json::json!({"ahead_by": ahead, "behind_by": behind, "base_commit": {"sha": if merged { "squashed" } else { "base" }}}),
                            );
                        }
                        if path.ends_with(&format!("/branches/{own}")) {
                            return reply(
                                200,
                                serde_json::json!({
                                    "name": own, "protected": false, "commit": {"sha": TIP}
                                }),
                            );
                        }
                        if method == axum::http::Method::GET && path.ends_with("/pulls") {
                            return reply(
                                200,
                                serde_json::json!([{
                                    "number": 1, "title": "t", "state": "closed",
                                    "html_url": "u", "created_at": "c", "mergeable": null,
                                    "merged_at": "2026-11-01T00:00:00Z",
                                    "head": {"ref": own, "sha": TIP},
                                    "base": {"ref": "main", "sha": "b"},
                                    "user": {"login": "alice", "email": null, "name": null},
                                }]),
                            );
                        }
                        if method == axum::http::Method::PUT {
                            puts.fetch_add(1, SeqCst);
                            if fail_put.load(SeqCst) {
                                return reply(409, serde_json::json!({"message": "conflict"}));
                            }
                            return reply(200, serde_json::json!({"content": {"sha": "abc123"}}));
                        }
                        reply(404, serde_json::json!({"message": "Not Found"}))
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
            provider.write_mode = GitHubWriteMode::BranchWorkflow {
                branch: own.clone(),
            };
            let (_dir, file) = a_file();
            // The window ran out: as if the last check were older than it.
            let age = |provider: &mut GitHubProvider| {
                provider.last_branch_check = provider.last_branch_check.map(|at| {
                    at.checked_sub(BRANCH_CHECK_WINDOW + std::time::Duration::from_secs(1))
                        .unwrap()
                });
            };

            const N: usize = 20;
            for n in 0..N {
                provider
                    .upload(&file, &format!("/f{n}.txt"), None)
                    .await
                    .unwrap();
            }
            assert_eq!((puts.load(SeqCst), compares.load(SeqCst)), (N, 1));

            // Unchanged after the window: one more classification, then quiet.
            age(&mut provider);
            provider.upload(&file, "/g.txt", None).await.unwrap();
            provider.upload(&file, "/h.txt", None).await.unwrap();
            assert_eq!((puts.load(SeqCst), compares.load(SeqCst)), (N + 2, 2));

            // A failed write forces the next check, inside the window too.
            fail_put.store(true, SeqCst);
            assert!(provider.upload(&file, "/x.txt", None).await.is_err());
            fail_put.store(false, SeqCst);
            provider.upload(&file, "/y.txt", None).await.unwrap();
            assert_eq!(compares.load(SeqCst), 3);

            // Merged inside the window: that window's writes can land, and
            // the first write after it is refused, with nothing sent.
            merged.store(true, SeqCst);
            provider.upload(&file, "/inside.txt", None).await.unwrap();
            let landed = puts.load(SeqCst);
            age(&mut provider);
            assert!(matches!(
                provider.upload(&file, "/after.txt", None).await,
                Err(ProviderError::TargetChanged)
            ));
            assert_eq!(
                puts.load(SeqCst),
                landed,
                "nothing written after the window"
            );

            // Merged between two writes farther apart than the window: the
            // next write is refused.
            let mut later = GitHubProvider::protected_for_test(format!("http://{addr}"));
            later.write_mode = GitHubWriteMode::BranchWorkflow {
                branch: own.clone(),
            };
            merged.store(false, SeqCst);
            later.upload(&file, "/a.txt", None).await.unwrap();
            merged.store(true, SeqCst);
            age(&mut later);
            let before = puts.load(SeqCst);
            assert!(matches!(
                later.upload(&file, "/b.txt", None).await,
                Err(ProviderError::TargetChanged)
            ));
            assert_eq!(puts.load(SeqCst), before);
            server.abort();
        }

        /// CodeRabbit review 5907590915 (additional comment on 764-765): the
        /// writes inside the window MOVE the tip past the merged head, as
        /// GitHub does (here every PUT appends a commit to its branch).
        ///
        /// The steady state first: a reused branch whose earlier pull
        /// requests were squash-merged (it is ahead and behind), one of them
        /// with a head no longer in the repository (its comparison answers
        /// 404). Writes across three windows are not refused, nothing is
        /// poisoned, and each of those heads is compared with the anchor once
        /// for the session, not once per window. The same after a reconnect.
        ///
        /// Then the merge: merged at the tip of one in-window write, one more
        /// in-window write lands, and the first write after the window is
        /// refused with nothing sent, because the merged head descends from
        /// the anchor, taken before the session's first write (the tip that
        /// write was made on, not the one it made). The reconnect: the walk
        /// at connect picks the same branch as pending (a merge before this
        /// new session, writes since), and its writes are not refused, across
        /// the window too, so the refusal cannot loop. Another branch of the
        /// session takes its own anchor. A comparison to the anchor that fails
        /// without an answer fails that write and poisons nothing, and the
        /// next write decides.
        #[tokio::test]
        async fn a_merge_inside_the_window_is_refused_after_it_though_the_writes_moved_the_tip() {
            use std::collections::HashMap;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
            use std::sync::Mutex;

            #[derive(Default)]
            struct Repo {
                /// Each branch's commits, oldest first: its tip is the last.
                chains: HashMap<String, Vec<String>>,
                /// The heads of the merged pull requests from the own branch.
                merged_heads: Vec<String>,
            }
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let other = format!("{own}-2");
            let repo = Arc::new(Mutex::new(Repo::default()));
            {
                let mut r = repo.lock().unwrap();
                r.chains
                    .insert(own.clone(), vec!["p0".into(), "p1".into(), "c2".into()]);
                r.chains.insert(other.clone(), vec!["x0".into()]);
                // Merged before any session: two squash merges, and one whose
                // head is no longer in the repository.
                r.merged_heads = vec!["p0".into(), "p1".into(), "gone".into()];
            }
            let fail_anchor_compare = Arc::new(AtomicBool::new(false));
            let (puts, anchor_compares) =
                (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let state = (
                repo.clone(),
                fail_anchor_compare.clone(),
                puts.clone(),
                anchor_compares.clone(),
                own.clone(),
            );
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| {
                    let (repo, fail_anchor_compare, puts, anchor_compares, own) = state.clone();
                    async move {
                        use axum::response::IntoResponse;
                        let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                        let reply = |status: u16, json: serde_json::Value| {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                axum::Json(json),
                            )
                                .into_response()
                        };
                        let mut r = repo.lock().unwrap();
                        if let Some((_, range)) = path.split_once("/compare/") {
                            let (from, to) = range.split_once("...").unwrap();
                            if from == "main" {
                                // Merged: the base holds squash commits the
                                // branch lacks.
                                let behind = u64::from(to == own && !r.merged_heads.is_empty());
                                return reply(
                                    200,
                                    serde_json::json!({"ahead_by": 1, "behind_by": behind}),
                                );
                            }
                            // Anchor to a merged head, both on the own chain.
                            anchor_compares.fetch_add(1, SeqCst);
                            if fail_anchor_compare.load(SeqCst) {
                                return reply(500, serde_json::json!({"message": "boom"}));
                            }
                            let chain = &r.chains[&own];
                            let at = |sha: &str| chain.iter().position(|c| c == sha);
                            return match (at(from), at(to)) {
                                (Some(a), Some(h)) => reply(
                                    200,
                                    serde_json::json!({
                                        "ahead_by": h.saturating_sub(a),
                                        "behind_by": a.saturating_sub(h)
                                    }),
                                ),
                                _ => reply(404, serde_json::json!({"message": "Not Found"})),
                            };
                        }
                        if let Some((_, name)) = path.split_once("/branches/") {
                            if let Some(chain) = r.chains.get(name) {
                                return reply(
                                    200,
                                    serde_json::json!({
                                        "name": name, "protected": false,
                                        "commit": {"sha": chain.last().unwrap()}
                                    }),
                                );
                            }
                        }
                        if let Some((_, prefix)) = path.split_once("/git/matching-refs/heads/") {
                            let refs: Vec<_> = r
                                .chains
                                .keys()
                                .filter(|name| name.starts_with(prefix))
                                .map(|name| serde_json::json!({"ref": format!("refs/heads/{name}")}))
                                .collect();
                            return reply(200, serde_json::json!(refs));
                        }
                        if method == axum::http::Method::GET && path.ends_with("/pulls") {
                            let from_own = uri.query().is_some_and(|q| {
                                q.contains(&format!("head=o%3A{}&", urlencoding::encode(&own)))
                            });
                            let pulls: Vec<_> = r
                                .merged_heads
                                .iter()
                                .filter(|_| from_own)
                                .enumerate()
                                .map(|(n, head)| {
                                    serde_json::json!({
                                        "number": n + 1, "title": "t", "state": "closed",
                                        "html_url": "u", "created_at": "c", "mergeable": null,
                                        "merged_at": "2026-11-01T00:00:00Z",
                                        "head": {"ref": own, "sha": head},
                                        "base": {"ref": "main", "sha": "b"},
                                        "user": {"login": "alice", "email": null, "name": null},
                                    })
                                })
                                .collect();
                            return reply(200, serde_json::json!(pulls));
                        }
                        if method == axum::http::Method::PUT {
                            let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let branch = sent["branch"].as_str().unwrap().to_string();
                            let mark = if branch == own { "c" } else { "x" };
                            let chain = r.chains.get_mut(&branch).unwrap();
                            let next = format!("{mark}{}", chain.len());
                            chain.push(next.clone());
                            puts.fetch_add(1, SeqCst);
                            return reply(
                                200,
                                serde_json::json!({"content": {"sha": "abc"}, "commit": {"sha": next}}),
                            );
                        }
                        reply(404, serde_json::json!({"message": "Not Found"}))
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let on_own = |write_mode_branch: &str| {
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                provider.write_mode = GitHubWriteMode::BranchWorkflow {
                    branch: write_mode_branch.to_string(),
                };
                provider
            };
            let age = |provider: &mut GitHubProvider| {
                provider.last_branch_check = provider.last_branch_check.map(|at| {
                    at.checked_sub(BRANCH_CHECK_WINDOW + std::time::Duration::from_secs(1))
                        .unwrap()
                });
            };
            let tip = |repo: &Arc<Mutex<Repo>>| repo.lock().unwrap().chains[&own].last().cloned();
            let anchored = |provider: &GitHubProvider| {
                provider
                    .branch_anchor
                    .as_ref()
                    .map(|anchor| (anchor.branch.clone(), anchor.tip.clone()))
            };
            let pre_session = 3;
            let (_dir, file) = a_file();

            // The steady state, across three windows: no refusal, and each
            // earlier head compared once for the session.
            let mut steady = on_own(&own);
            for window in 0..3 {
                steady
                    .upload(&file, &format!("/s{window}a.txt"), None)
                    .await
                    .unwrap();
                steady
                    .upload(&file, &format!("/s{window}b.txt"), None)
                    .await
                    .unwrap();
                age(&mut steady);
            }
            assert!(!steady.poison.load(SeqCst));
            assert_eq!(anchor_compares.load(SeqCst), pre_session);
            // The reconnect: the walk at connect picks the branch, and the new
            // session settles those heads once again, for itself.
            let mut reconnected = GitHubProvider::protected_for_test(format!("http://{addr}"));
            let picked = reconnected.current_working_branch("main").await.unwrap();
            assert_eq!(picked, Some((own.clone(), WorkingBranchState::Pending)));
            reconnected.write_mode = GitHubWriteMode::BranchWorkflow {
                branch: own.clone(),
            };
            for window in 0..2 {
                reconnected
                    .upload(&file, &format!("/t{window}.txt"), None)
                    .await
                    .unwrap();
                age(&mut reconnected);
            }
            assert!(!reconnected.poison.load(SeqCst));
            assert_eq!(anchor_compares.load(SeqCst), 2 * pre_session);

            // The session's first write: the anchor is the tip it wrote on.
            let mut first = on_own(&own);
            let start = tip(&repo);
            first.upload(&file, "/f1.txt", None).await.unwrap();
            assert_eq!(
                anchored(&first),
                Some((own.clone(), start.clone().unwrap()))
            );
            // Merged at that write's tip; one more write inside the window.
            let merged_at = tip(&repo).unwrap();
            repo.lock().unwrap().merged_heads.push(merged_at.clone());
            first.upload(&file, "/f2.txt", None).await.unwrap();
            assert_ne!(tip(&repo), Some(merged_at), "the tip moved past the merge");
            // After the window: refused, nothing sent.
            age(&mut first);
            let landed = puts.load(SeqCst);
            assert!(matches!(
                first.upload(&file, "/f3.txt", None).await,
                Err(ProviderError::TargetChanged)
            ));
            assert_eq!(
                puts.load(SeqCst),
                landed,
                "nothing written after the window"
            );
            assert!(first.poison.load(SeqCst));
            assert_eq!(first.branch_anchor, None);

            // The reconnect: the walk at connect picks the branch as pending
            // (merged before this session, written since), and its writes go
            // on, across the window.
            let mut again = GitHubProvider::protected_for_test(format!("http://{addr}"));
            let picked = again.current_working_branch("main").await.unwrap();
            assert_eq!(picked, Some((own.clone(), WorkingBranchState::Pending)));
            again.write_mode = GitHubWriteMode::BranchWorkflow {
                branch: own.clone(),
            };
            let start = tip(&repo);
            again.upload(&file, "/g1.txt", None).await.unwrap();
            assert_eq!(anchored(&again), Some((own.clone(), start.unwrap())));
            age(&mut again);
            again.upload(&file, "/g2.txt", None).await.unwrap();
            assert!(!again.poison.load(SeqCst));

            // Another branch of the session: an anchor of its own.
            again.write_mode = GitHubWriteMode::BranchWorkflow {
                branch: other.clone(),
            };
            again.upload(&file, "/x.txt", None).await.unwrap();
            assert_eq!(anchored(&again), Some((other.clone(), "x0".to_string())));

            // A comparison to the anchor with no answer: that write fails,
            // nothing is poisoned or sent, and the next write decides.
            let mut late = on_own(&own);
            late.upload(&file, "/l1.txt", None).await.unwrap();
            let merged_at = tip(&repo).unwrap();
            repo.lock().unwrap().merged_heads.push(merged_at);
            late.upload(&file, "/l2.txt", None).await.unwrap();
            age(&mut late);
            fail_anchor_compare.store(true, SeqCst);
            let before = puts.load(SeqCst);
            let failed = late.upload(&file, "/l3.txt", None).await;
            assert!(
                failed.is_err() && !matches!(failed, Err(ProviderError::TargetChanged)),
                "{failed:?}"
            );
            assert!(!late.poison.load(SeqCst));
            assert_eq!(puts.load(SeqCst), before);
            fail_anchor_compare.store(false, SeqCst);
            assert!(matches!(
                late.upload(&file, "/l4.txt", None).await,
                Err(ProviderError::TargetChanged)
            ));
            assert_eq!(puts.load(SeqCst), before);
            server.abort();
        }

        /// CodeRabbit review 5907590915 (additional comment, 947-948): a branch
        /// only ahead of the base is no proof that nothing was merged in the
        /// session. Merged at the tip of an in-window write, one more write in
        /// the window, then the base merged into the branch (ahead, not
        /// behind): the first write after the window is refused with nothing
        /// sent. The cost, by request counts: a branch ahead with a base that
        /// stands still asks for no pull requests, window after window; a
        /// base that moved with nothing merged from the branch costs one page
        /// of pull requests and then nothing; an answer that names no base
        /// tip takes the lookup every time, never the quiet path; a check
        /// cancelled during the lookup leaves the base as it was, so the next
        /// check looks again; and a head settled earlier costs no comparison
        /// when the base moves again.
        #[tokio::test]
        async fn a_merge_the_base_was_merged_back_over_is_refused_after_the_window() {
            use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
            use std::sync::Mutex;

            #[derive(Default)]
            struct Repo {
                chain: Vec<String>,
                merged_heads: Vec<String>,
                base_tip: String,
                behind: u64,
                /// Answer the comparison with the base without its tip.
                old_shape: bool,
                stall_pulls: bool,
            }
            #[derive(Default)]
            struct Count {
                puts: AtomicUsize,
                pulls: AtomicUsize,
                base_compares: AtomicUsize,
                anchor_compares: AtomicUsize,
            }
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let repo = Arc::new(Mutex::new(Repo {
                chain: vec!["p0".into(), "c1".into()],
                base_tip: "b0".into(),
                ..Repo::default()
            }));
            let count = Arc::new(Count::default());
            let state = (repo.clone(), count.clone(), own.clone());
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let (repo, count, own) = state.clone();
                    async move {
                        use axum::response::IntoResponse;
                        let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                        let reply = |status: u16, json: serde_json::Value| {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                axum::Json(json),
                            )
                                .into_response()
                        };
                        let is_pulls = method == axum::http::Method::GET && path.ends_with("/pulls");
                        if is_pulls {
                            count.pulls.fetch_add(1, SeqCst);
                            if repo.lock().unwrap().stall_pulls {
                                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                            }
                        }
                        let mut r = repo.lock().unwrap();
                        if let Some((_, range)) = path.split_once("/compare/") {
                            let (from, to) = range.split_once("...").unwrap();
                            if from == "main" {
                                count.base_compares.fetch_add(1, SeqCst);
                                let mut answer =
                                    serde_json::json!({"ahead_by": 1, "behind_by": r.behind});
                                if !r.old_shape {
                                    answer["base_commit"] = serde_json::json!({"sha": r.base_tip});
                                }
                                return reply(200, answer);
                            }
                            count.anchor_compares.fetch_add(1, SeqCst);
                            let at = |sha: &str| r.chain.iter().position(|c| c == sha);
                            return match (at(from), at(to)) {
                                (Some(a), Some(h)) => reply(
                                    200,
                                    serde_json::json!({
                                        "ahead_by": h.saturating_sub(a),
                                        "behind_by": a.saturating_sub(h)
                                    }),
                                ),
                                _ => reply(404, serde_json::json!({"message": "Not Found"})),
                            };
                        }
                        if path.ends_with(&format!("/branches/{own}")) {
                            return reply(
                                200,
                                serde_json::json!({
                                    "name": own, "protected": false,
                                    "commit": {"sha": r.chain.last().unwrap()}
                                }),
                            );
                        }
                        if is_pulls {
                            let pulls: Vec<_> = r
                                .merged_heads
                                .iter()
                                .map(|head| {
                                    serde_json::json!({
                                        "number": 1, "title": "t", "state": "closed",
                                        "html_url": "u", "created_at": "c", "mergeable": null,
                                        "merged_at": "2026-11-01T00:00:00Z",
                                        "head": {"ref": own, "sha": head},
                                        "base": {"ref": "main", "sha": "b"},
                                        "user": {"login": "alice", "email": null, "name": null},
                                    })
                                })
                                .collect();
                            return reply(200, serde_json::json!(pulls));
                        }
                        if method == axum::http::Method::PUT {
                            let next = format!("c{}", r.chain.len());
                            r.chain.push(next.clone());
                            count.puts.fetch_add(1, SeqCst);
                            return reply(
                                200,
                                serde_json::json!({"content": {"sha": "abc"}, "commit": {"sha": next}}),
                            );
                        }
                        reply(404, serde_json::json!({"message": "Not Found"}))
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let session = || {
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                provider.write_mode = GitHubWriteMode::BranchWorkflow {
                    branch: own.clone(),
                };
                provider
            };
            fn age(provider: &mut GitHubProvider) {
                provider.last_branch_check = provider.last_branch_check.map(|at| {
                    at.checked_sub(BRANCH_CHECK_WINDOW + std::time::Duration::from_secs(1))
                        .unwrap()
                });
            }
            let (_dir, file) = a_file();
            let pulls = || count.pulls.load(SeqCst);
            let puts = || count.puts.load(SeqCst);
            let anchor_compares = || count.anchor_compares.load(SeqCst);

            // The base stands still: windows of writes, no pull request asked.
            let mut steady = session();
            for window in 0..3 {
                steady
                    .upload(&file, &format!("/s{window}.txt"), None)
                    .await
                    .unwrap();
                age(&mut steady);
            }
            assert_eq!(count.base_compares.load(SeqCst), 3, "one check per window");
            assert_eq!(pulls(), 0, "a base that stands still needs no lookup");
            // The base moves, nothing of the branch merged (the pre-session
            // merge at p0 is settled): one page, one comparison, then quiet.
            repo.lock().unwrap().merged_heads = vec!["p0".into()];
            repo.lock().unwrap().base_tip = "b1".into();
            steady.upload(&file, "/m1.txt", None).await.unwrap();
            assert_eq!((pulls(), anchor_compares()), (1, 1));
            age(&mut steady);
            steady.upload(&file, "/m2.txt", None).await.unwrap();
            assert_eq!(pulls(), 1, "quiet again once the move was looked behind");
            // Moved again: one page, and the settled head costs no comparison.
            repo.lock().unwrap().base_tip = "b2".into();
            age(&mut steady);
            steady.upload(&file, "/m3.txt", None).await.unwrap();
            assert_eq!((pulls(), anchor_compares()), (2, 1));
            // A lookup cancelled: the base it had not recorded is looked behind
            // again by the next check, which then goes quiet.
            repo.lock().unwrap().base_tip = "b3".into();
            repo.lock().unwrap().stall_pulls = true;
            age(&mut steady);
            let cancelled = tokio::time::timeout(
                std::time::Duration::from_millis(300),
                steady.upload(&file, "/cancelled.txt", None),
            )
            .await;
            assert!(cancelled.is_err());
            repo.lock().unwrap().stall_pulls = false;
            steady
                .upload(&file, "/after-cancel.txt", None)
                .await
                .unwrap();
            assert_eq!(pulls(), 4, "the cancelled lookup and the one after it");
            age(&mut steady);
            steady.upload(&file, "/quiet.txt", None).await.unwrap();
            assert_eq!(pulls(), 4);
            // An answer that names no base tip: the lookup every window.
            repo.lock().unwrap().old_shape = true;
            for window in 0..2 {
                age(&mut steady);
                steady
                    .upload(&file, &format!("/old{window}.txt"), None)
                    .await
                    .unwrap();
            }
            assert_eq!(pulls(), 6, "never the quiet path without a base tip");
            assert!(!steady.poison.load(SeqCst));
            repo.lock().unwrap().old_shape = false;

            // The defect: merged at the tip of an in-window write, one more
            // write, then the base merged into the branch: ahead, not behind.
            let mut session = session();
            session.upload(&file, "/w1.txt", None).await.unwrap();
            {
                let mut r = repo.lock().unwrap();
                let merged_at = r.chain.last().cloned().unwrap();
                r.merged_heads.push(merged_at);
                r.base_tip = "squash".into();
                r.behind = 1;
            }
            session.upload(&file, "/w2.txt", None).await.unwrap();
            {
                let mut r = repo.lock().unwrap();
                r.chain.push("merge-of-main".into());
                r.base_tip = "squash".into();
                r.behind = 0;
            }
            age(&mut session);
            let sent = puts();
            assert!(matches!(
                session.upload(&file, "/w3.txt", None).await,
                Err(ProviderError::TargetChanged)
            ));
            assert_eq!(puts(), sent, "nothing written after the window");
            server.abort();
        }

        /// CodeRabbit 4576777951 and Greptile 4576738872: a branch check that
        /// is cancelled (Stop, a timeout dropping the write) keeps the
        /// session's anchor. Merged at the tip of an in-window write, one more
        /// in-window write, then the first write after the window is cancelled
        /// while its check waits on GitHub, at each wait it has (the compare
        /// with the base, the tip, the pull requests, the compare with the
        /// anchor): nothing is sent, the anchor is the one taken before the
        /// session's first write, and the retry on the same provider is
        /// refused with nothing sent. The first check cancelled too: before
        /// the anchor is read (no anchor is left, and the next check reads it
        /// before the session's first write), and after it is read (it
        /// stands): either way the merge later in the session is refused.
        #[tokio::test]
        async fn a_cancelled_branch_check_keeps_the_sessions_anchor() {
            use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
            use std::sync::Mutex;

            #[derive(Default)]
            struct Repo {
                chain: Vec<String>,
                merged_heads: Vec<String>,
                /// The request kind that stalls (never answers in time).
                stall: Option<&'static str>,
            }
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let repo = Arc::new(Mutex::new(Repo {
                chain: vec!["c0".into()],
                ..Repo::default()
            }));
            let puts = Arc::new(AtomicUsize::new(0));
            let state = (repo.clone(), puts.clone(), own.clone());
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let (repo, puts, own) = state.clone();
                    async move {
                        use axum::response::IntoResponse;
                        let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                        let reply = |status: u16, json: serde_json::Value| {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                axum::Json(json),
                            )
                                .into_response()
                        };
                        let kind = match path.split_once("/compare/") {
                            Some((_, range)) if range.starts_with("main...") => "base compare",
                            Some(_) => "anchor compare",
                            None if path.ends_with(&format!("/branches/{own}")) => "tip",
                            None if method == axum::http::Method::GET && path.ends_with("/pulls") => {
                                "pulls"
                            }
                            None if method == axum::http::Method::PUT => "put",
                            None => "other",
                        };
                        let stalls = repo.lock().unwrap().stall == Some(kind);
                        if stalls {
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        }
                        let mut r = repo.lock().unwrap();
                        let at = |chain: &[String], sha: &str| chain.iter().position(|c| c == sha);
                        match kind {
                            "base compare" => {
                                let behind = u64::from(!r.merged_heads.is_empty());
                                reply(200, serde_json::json!({"ahead_by": 1, "behind_by": behind}))
                            }
                            "anchor compare" => {
                                let (_, range) = path.split_once("/compare/").unwrap();
                                let (from, to) = range.split_once("...").unwrap();
                                match (at(&r.chain, from), at(&r.chain, to)) {
                                    (Some(a), Some(h)) => reply(
                                        200,
                                        serde_json::json!({
                                            "ahead_by": h.saturating_sub(a),
                                            "behind_by": a.saturating_sub(h)
                                        }),
                                    ),
                                    _ => reply(404, serde_json::json!({"message": "Not Found"})),
                                }
                            }
                            "tip" => reply(
                                200,
                                serde_json::json!({
                                    "name": own, "protected": false,
                                    "commit": {"sha": r.chain.last().unwrap()}
                                }),
                            ),
                            "pulls" => {
                                let pulls: Vec<_> = r
                                    .merged_heads
                                    .iter()
                                    .map(|head| {
                                        serde_json::json!({
                                            "number": 1, "title": "t", "state": "closed",
                                            "html_url": "u", "created_at": "c", "mergeable": null,
                                            "merged_at": "2026-11-01T00:00:00Z",
                                            "head": {"ref": own, "sha": head},
                                            "base": {"ref": "main", "sha": "b"},
                                            "user": {"login": "alice", "email": null, "name": null},
                                        })
                                    })
                                    .collect();
                                reply(200, serde_json::json!(pulls))
                            }
                            "put" => {
                                let next = format!("c{}", r.chain.len());
                                r.chain.push(next.clone());
                                puts.fetch_add(1, SeqCst);
                                reply(
                                    200,
                                    serde_json::json!({"content": {"sha": "abc"}, "commit": {"sha": next}}),
                                )
                            }
                            _ => reply(404, serde_json::json!({"message": "Not Found"})),
                        }
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let session = || {
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                provider.write_mode = GitHubWriteMode::BranchWorkflow {
                    branch: own.clone(),
                };
                provider
            };
            fn age(provider: &mut GitHubProvider) {
                provider.last_branch_check = provider.last_branch_check.map(|at| {
                    at.checked_sub(BRANCH_CHECK_WINDOW + std::time::Duration::from_secs(1))
                        .unwrap()
                });
            }
            fn tip(repo: &Mutex<Repo>) -> String {
                repo.lock().unwrap().chain.last().cloned().unwrap()
            }
            fn stall(repo: &Mutex<Repo>, kind: Option<&'static str>) {
                repo.lock().unwrap().stall = kind;
            }
            fn anchored(provider: &GitHubProvider) -> Option<String> {
                provider
                    .branch_anchor
                    .as_ref()
                    .map(|anchor| anchor.tip.clone())
            }
            async fn cancelled(provider: &mut GitHubProvider, file: &str, name: &str) {
                let attempt = tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    provider.upload(file, name, None),
                )
                .await;
                assert!(attempt.is_err(), "{name}: the write was cancelled");
            }
            // A session's write, a merge at its tip, one more write in the
            // window, then the window ends: the check that follows.
            async fn merged_in_window(
                provider: &mut GitHubProvider,
                file: &str,
                repo: &Mutex<Repo>,
            ) {
                provider.upload(file, "/w1.txt", None).await.unwrap();
                let merged_at = tip(repo);
                repo.lock().unwrap().merged_heads.push(merged_at);
                provider.upload(file, "/w2.txt", None).await.unwrap();
                age(provider);
            }
            let (_dir, file) = a_file();

            for kind in ["base compare", "tip", "pulls", "anchor compare"] {
                repo.lock().unwrap().merged_heads.clear();
                let mut provider = session();
                let start = tip(&repo);
                merged_in_window(&mut provider, &file, &repo).await;
                let sent = puts.load(SeqCst);
                stall(&repo, Some(kind));
                cancelled(&mut provider, &file, &format!("/{kind} cancelled.txt")).await;
                stall(&repo, None);
                assert_eq!(puts.load(SeqCst), sent, "{kind}: nothing sent");
                assert_eq!(
                    anchored(&provider),
                    Some(start),
                    "{kind}: the anchor stands"
                );
                assert!(
                    matches!(
                        provider.upload(&file, "/retry.txt", None).await,
                        Err(ProviderError::TargetChanged)
                    ),
                    "{kind}: the retry is refused"
                );
                assert_eq!(puts.load(SeqCst), sent, "{kind}: nothing sent on the retry");
            }

            // The first check cancelled, before and after it reads the tip.
            for kind in ["tip", "base compare"] {
                repo.lock().unwrap().merged_heads.clear();
                let mut provider = session();
                let start = tip(&repo);
                stall(&repo, Some(kind));
                cancelled(&mut provider, &file, &format!("/first {kind}.txt")).await;
                stall(&repo, None);
                let read_already = kind == "base compare";
                assert_eq!(
                    anchored(&provider),
                    read_already.then(|| start.clone()),
                    "{kind}: the anchor of the first check"
                );
                merged_in_window(&mut provider, &file, &repo).await;
                assert_eq!(
                    anchored(&provider),
                    Some(start),
                    "{kind}: read before any write"
                );
                let sent = puts.load(SeqCst);
                assert!(matches!(
                    provider.upload(&file, "/after.txt", None).await,
                    Err(ProviderError::TargetChanged)
                ));
                assert_eq!(
                    puts.load(SeqCst),
                    sent,
                    "{kind}: nothing sent after the window"
                );
            }
            server.abort();
        }

        /// CodeRabbit 4574777431 (X3): a write answered 200 whose body is not
        /// JSON, or stalls past the read timeout, is not a write that
        /// succeeded. With a classification still inside the window, the next
        /// write classifies the branch again rather than skip the check; an
        /// answer read to its end lets the next write skip it.
        #[tokio::test]
        async fn a_write_whose_success_body_fails_forces_the_next_check() {
            use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering::SeqCst};
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            for (case, body) in [
                ("invalid body", 1u8),
                ("stalled body", 2),
                ("whole body", 0),
            ] {
                let answer = Arc::new(AtomicU8::new(body));
                let compares = Arc::new(AtomicUsize::new(0));
                let state = (answer.clone(), compares.clone());
                let app = axum::Router::new().fallback(axum::routing::any(
                    move |method: axum::http::Method, uri: axum::http::Uri| {
                        let (answer, compares) = state.clone();
                        async move {
                            use axum::response::IntoResponse;
                            let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                            let json = |status: u16, body: String| {
                                (
                                    axum::http::StatusCode::from_u16(status).unwrap(),
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    axum::body::Body::from(body),
                                )
                                    .into_response()
                            };
                            if path.contains("/compare/") {
                                compares.fetch_add(1, SeqCst);
                                return json(
                                    200,
                                    r#"{"ahead_by": 1, "behind_by": 0, "base_commit": {"sha": "base"}}"#.into(),
                                );
                            }
                            if method == axum::http::Method::PUT && path.contains("/contents/") {
                                return match answer.swap(0, SeqCst) {
                                    1 => json(200, "not json".into()),
                                    2 => {
                                        use futures_util::StreamExt as _;
                                        let first = futures_util::stream::once(async {
                                            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                                                b"{\"content\":",
                                            ))
                                        });
                                        (
                                            axum::http::StatusCode::OK,
                                            [(
                                                axum::http::header::CONTENT_TYPE,
                                                "application/json",
                                            )],
                                            axum::body::Body::from_stream(
                                                first.chain(futures_util::stream::pending()),
                                            ),
                                        )
                                            .into_response()
                                    }
                                    _ => json(200, r#"{"content": {"sha": "abc123"}}"#.into()),
                                };
                            }
                            json(404, r#"{"message": "Not Found"}"#.into())
                        }
                    },
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                provider.client.client = reqwest::Client::builder()
                    .read_timeout(std::time::Duration::from_millis(300))
                    .build()
                    .unwrap();
                provider.write_mode = GitHubWriteMode::BranchWorkflow {
                    branch: own.clone(),
                };
                // A write that succeeded, its classification just made: the
                // window is open, on this branch.
                provider.client.last_tree_write_ok = true;
                provider.last_branch_check = Some(std::time::Instant::now());
                provider.branch_anchor = Some(WorkingBranchAnchor {
                    branch: own.clone(),
                    tip: TIP.to_string(),
                    settled: Default::default(),
                    base: AnchoredBase::First,
                });
                let (_dir, file) = a_file();
                let first = provider.upload(&file, "/a.txt", None).await;
                assert_eq!(compares.load(SeqCst), 0, "{case}: inside the window");
                assert_eq!(first.is_err(), body != 0, "{case}: {first:?}");
                assert_eq!(provider.client.last_tree_write_ok, body == 0, "{case}");
                provider.upload(&file, "/b.txt", None).await.unwrap();
                assert_eq!(
                    compares.load(SeqCst),
                    usize::from(body != 0),
                    "{case}: the next write classifies again only after a failed body"
                );
                server.abort();
            }
        }

        /// CodeRabbit 4574777433 (X4): the fallback goes to a working branch
        /// another client left pending work on, where the file is not what it
        /// is on `main`. The request is built from the working branch's state:
        /// its SHA for an update (never `main`'s), no SHA for a create, and
        /// the commit message that says which.
        #[tokio::test]
        async fn the_fallback_write_is_built_from_the_working_branch_file() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            for (case, on_main, on_own, wording) in [
                (
                    "different SHAs",
                    Some("sha-main"),
                    Some("sha-own"),
                    "Update a.txt",
                ),
                ("only on main", Some("sha-main"), None, "Create a.txt"),
                (
                    "only on the working branch",
                    None,
                    Some("sha-own"),
                    "Update a.txt",
                ),
            ] {
                let log = Arc::new(Mutex::new(Vec::<String>::new()));
                let seen = log.clone();
                let own_name = own.clone();
                let app = axum::Router::new().fallback(axum::routing::any(
                    move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                        let (seen, own) = (seen.clone(), own_name.clone());
                        async move {
                            use axum::response::IntoResponse;
                            let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                            let query = urlencoding::decode(uri.query().unwrap_or(""))
                                .unwrap()
                                .into_owned();
                            let reply = |status: u16, json: serde_json::Value| {
                                (
                                    axum::http::StatusCode::from_u16(status).unwrap(),
                                    axum::Json(json),
                                )
                                    .into_response()
                            };
                            let not_found = serde_json::json!({"message": "Not Found"});
                            let file = |sha: Option<&str>| match sha {
                                Some(sha) => reply(
                                    200,
                                    serde_json::json!({
                                        "name": "a.txt", "path": "a.txt", "type": "file",
                                        "size": 1, "sha": sha,
                                    }),
                                ),
                                None => reply(404, not_found.clone()),
                            };
                            if method != axum::http::Method::GET {
                                seen.lock().unwrap().push(format!("{method} {path} {body}"));
                            }
                            if path.ends_with("/branches/main") {
                                return reply(
                                    200,
                                    serde_json::json!({
                                        "name": "main", "protected": true,
                                        "commit": {"sha": "0123456789abcdef0123456789abcdef01234567"}
                                    }),
                                );
                            }
                            if method == axum::http::Method::GET && path.ends_with("/contents/a.txt") {
                                return if query.contains(&format!("ref={own}")) {
                                    file(on_own)
                                } else {
                                    file(on_main)
                                };
                            }
                            if path.contains("/git/matching-refs/heads/") {
                                return reply(200, serde_json::json!([{"ref": format!("refs/heads/{own}")}]));
                            }
                            if path.contains("/compare/") {
                                // Pending work another client made.
                                return reply(200, serde_json::json!({"ahead_by": 1, "behind_by": 0}));
                            }
                            if method == axum::http::Method::PUT && body.contains("\"branch\":\"main\"") {
                                return reply(
                                    403,
                                    serde_json::json!({"message": "Protected branch update failed"}),
                                );
                            }
                            if method == axum::http::Method::PUT {
                                // As GitHub: an update names the SHA the file has
                                // on this branch, a create names none.
                                let sha = serde_json::from_str::<serde_json::Value>(&body)
                                    .ok()
                                    .and_then(|b| b.get("sha").and_then(|s| s.as_str()).map(str::to_string));
                                return if sha.as_deref() == on_own {
                                    reply(201, serde_json::json!({"content": {"sha": "sha-new"}}))
                                } else {
                                    reply(409, serde_json::json!({"message": "a.txt does not match"}))
                                };
                            }
                            reply(404, not_found)
                        }
                    },
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                let (_dir, file) = a_file();
                provider
                    .upload(&file, "/a.txt", None)
                    .await
                    .unwrap_or_else(|e| panic!("{case}: {e:?}"));
                let writes = log.lock().unwrap().clone();
                let fallback = writes
                    .iter()
                    .find(|w| w.starts_with("PUT ") && w.contains(&format!("\"branch\":\"{own}\"")))
                    .unwrap_or_else(|| panic!("{case}: {writes:?}"));
                let body: serde_json::Value = serde_json::from_str(
                    fallback
                        .split_once(' ')
                        .unwrap()
                        .1
                        .split_once(' ')
                        .unwrap()
                        .1,
                )
                .unwrap();
                assert_eq!(body.get("sha").and_then(|s| s.as_str()), on_own, "{case}");
                assert!(
                    body["message"].as_str().unwrap().starts_with(wording),
                    "{case}: {body}"
                );
                assert_eq!(provider.working_branch(), Some(own.as_str()), "{case}");
                server.abort();
            }
        }

        /// The other half of T4: an upload dropped BEFORE any write request
        /// for the working branch was sent (while the fallback still lists
        /// the working branches, or reads the destination file on the one it
        /// chose, X4) wrote nothing there, so the session is neither switched
        /// nor poisoned and the next write goes on. (Dropped while that write
        /// request is in flight, it is poisoned:
        /// `a_fallback_write_whose_answer_is_lost_poisons_the_session`.)
        #[tokio::test]
        async fn a_fallback_dropped_before_its_write_is_sent_leaves_the_session_unpoisoned() {
            use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            // CodeRabbit 4574777433 (X4): the destination read is a request
            // between the refusal on `main` and the fallback write; dropped,
            // or answered 5xx, it fails the upload with nothing written.
            for held in [
                "the working-branch listing",
                "the destination read",
                "a destination read answered 502",
            ] {
                let hold = Arc::new(AtomicBool::new(true));
                let log = Arc::new(Mutex::new(Vec::<String>::new()));
                let state = (hold.clone(), log.clone(), own.clone(), held);
                let app = axum::Router::new().fallback(axum::routing::any(
                    move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                        let (hold, log, own, held) = state.clone();
                        async move {
                            use axum::response::IntoResponse;
                            let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                            let query = urlencoding::decode(uri.query().unwrap_or(""))
                                .unwrap()
                                .into_owned();
                            let reply = |status: u16, json: serde_json::Value| {
                                (
                                    axum::http::StatusCode::from_u16(status).unwrap(),
                                    axum::Json(json),
                                )
                                    .into_response()
                            };
                            if method != axum::http::Method::GET {
                                log.lock().unwrap().push(format!("{method} {path} {body}"));
                            }
                            let stall = || async {
                                if hold.load(SeqCst) {
                                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                                }
                            };
                            if path.ends_with("/branches/main") {
                                return reply(
                                    200,
                                    serde_json::json!({
                                        "name": "main", "protected": true,
                                        "commit": {"sha": "0123456789abcdef0123456789abcdef01234567"}
                                    }),
                                );
                            }
                            if path.contains("/git/matching-refs/heads/") {
                                if held == "the working-branch listing" {
                                    stall().await;
                                }
                                return reply(200, serde_json::json!([{"ref": format!("refs/heads/{own}")}]));
                            }
                            if path.contains("/compare/") {
                                return reply(200, serde_json::json!({"ahead_by": 1, "behind_by": 0}));
                            }
                            if method == axum::http::Method::GET && query.contains(&format!("ref={own}")) {
                                if held == "the destination read" {
                                    stall().await;
                                }
                                if held == "a destination read answered 502" && hold.load(SeqCst) {
                                    return reply(502, serde_json::json!({"message": "Bad gateway"}));
                                }
                                return reply(404, serde_json::json!({"message": "Not Found"}));
                            }
                            if method == axum::http::Method::PUT && body.contains("\"branch\":\"main\"") {
                                return reply(
                                    403,
                                    serde_json::json!({"message": "Protected branch update failed"}),
                                );
                            }
                            if method == axum::http::Method::PUT {
                                return reply(201, serde_json::json!({"content": {"sha": "abc123"}}));
                            }
                            reply(404, serde_json::json!({"message": "Not Found"}))
                        }
                    },
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                let (_dir, file) = a_file();
                // A read answered 5xx is retried once after a second; a held
                // one is dropped at half a second.
                let window = if held.ends_with("502") { 5_000 } else { 500 };
                let dropped = tokio::time::timeout(
                    std::time::Duration::from_millis(window),
                    provider.upload(&file, "/a.txt", None),
                )
                .await;
                if held.ends_with("502") {
                    assert!(
                        matches!(dropped, Ok(Err(_))),
                        "{held}: the upload fails: {dropped:?}"
                    );
                } else {
                    assert!(dropped.is_err(), "{held}: the upload is held, then dropped");
                }
                let to_own = |log: &Arc<Mutex<Vec<String>>>| {
                    log.lock()
                        .unwrap()
                        .iter()
                        .filter(|w| w.contains(&own))
                        .count()
                };
                assert_eq!(
                    to_own(&log),
                    0,
                    "{held}: nothing was sent for the working branch"
                );
                assert!(
                    provider.refuse_when_poisoned().is_ok(),
                    "{held}: not poisoned"
                );
                assert_eq!(provider.working_branch(), None, "{held}: not switched");
                // The next write is served: the fallback runs again and lands.
                hold.store(false, SeqCst);
                provider.upload(&file, "/a.txt", None).await.unwrap();
                assert_eq!(to_own(&log), 1, "{held}");
                server.abort();
            }
        }

        /// What the T1 API holds for one working-branch name.
        #[derive(Clone, Copy, Debug)]
        struct Held {
            ahead: u64,
            behind: u64,
            /// A pull request from it merged at its tip.
            merged: bool,
        }

        /// A GitHub API for T1: `main` protected at `BASE`; the working
        /// branch `own` (and `own-2`) held as given, or missing. The first
        /// create of `own` is refused with a 422 when `created_meanwhile`
        /// says what another client made of it; the first fast-forward of
        /// `own` is refused with a 422 when `moved_meanwhile` says what it
        /// became. Every write is logged.
        async fn contested(
            own: String,
            held: Option<Held>,
            created_meanwhile: Option<Held>,
            moved_meanwhile: Option<Held>,
        ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
            struct Remote {
                own: Option<Held>,
                second: Option<Held>,
                created_meanwhile: Option<Held>,
                moved_meanwhile: Option<Held>,
            }
            let remote = Arc::new(Mutex::new(Remote {
                own: held,
                second: None,
                created_meanwhile,
                moved_meanwhile,
            }));
            let log = Arc::new(Mutex::new(Vec::new()));
            let seen = log.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                    let (remote, seen, own) = (remote.clone(), seen.clone(), own.clone());
                    async move {
                        use axum::response::IntoResponse;
                        let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                        let query = urlencoding::decode(uri.query().unwrap_or(""))
                            .unwrap()
                            .into_owned();
                        let reply = |status: u16, json: serde_json::Value| {
                            (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(json))
                                .into_response()
                        };
                        if method != axum::http::Method::GET {
                            seen.lock().unwrap().push(format!("{method} {path} {body}"));
                        }
                        let second = format!("{own}-2");
                        let mut remote = remote.lock().unwrap();
                        let held = |remote: &Remote, name: &str| {
                            if name == own {
                                remote.own
                            } else if name == second {
                                remote.second
                            } else {
                                None
                            }
                        };
                        let not_found = serde_json::json!({"message": "Not Found"});
                        if path.ends_with("/branches/main") {
                            return reply(200, serde_json::json!({
                                "name": "main", "protected": true, "commit": {"sha": BASE}
                            }));
                        }
                        if path.contains("/git/matching-refs/heads/") {
                            let refs: Vec<_> = [own.clone(), second.clone()]
                                .into_iter()
                                .filter(|name| held(&remote, name).is_some())
                                .map(|name| serde_json::json!({"ref": format!("refs/heads/{name}")}))
                                .collect();
                            return reply(200, serde_json::json!(refs));
                        }
                        if let Some(name) = path.split_once("/branches/").map(|(_, n)| n.to_string()) {
                            return match held(&remote, &name) {
                                Some(_) => reply(200, serde_json::json!({
                                    "name": name, "protected": false, "commit": {"sha": TIP}
                                })),
                                None => reply(404, not_found),
                            };
                        }
                        if let Some((_, range)) = path.split_once("/compare/") {
                            let head = range.split_once("...").map(|(_, h)| h).unwrap_or("");
                            return match held(&remote, head) {
                                Some(h) => reply(200, serde_json::json!({"ahead_by": h.ahead, "behind_by": h.behind})),
                                None => reply(404, not_found),
                            };
                        }
                        if method == axum::http::Method::GET && path.ends_with("/pulls") {
                            let head = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("head=o:"))
                                .unwrap_or("")
                                .to_string();
                            let merged = held(&remote, &head).is_some_and(|h| h.merged);
                            let pulls = if merged {
                                serde_json::json!([{
                                    "number": 1, "title": "t", "state": "closed",
                                    "html_url": "u", "created_at": "c", "mergeable": null,
                                    "merged_at": "2026-11-01T00:00:00Z",
                                    "head": {"ref": head, "sha": TIP},
                                    "base": {"ref": "main", "sha": "b"},
                                    "user": {"login": "alice", "email": null, "name": null},
                                }])
                            } else {
                                serde_json::json!([])
                            };
                            return reply(200, pulls);
                        }
                        if method == axum::http::Method::POST && path.ends_with("/git/refs") {
                            if body.contains(&format!("refs/heads/{own}\"")) {
                                if let Some(made) = remote.created_meanwhile.take() {
                                    remote.own = Some(made);
                                    return reply(422, serde_json::json!({"message": "Reference already exists"}));
                                }
                                remote.own = Some(Held { ahead: 0, behind: 0, merged: false });
                            } else {
                                remote.second = Some(Held { ahead: 0, behind: 0, merged: false });
                            }
                            return reply(201, serde_json::json!({"ref": "r"}));
                        }
                        if method == axum::http::Method::PATCH {
                            if path.ends_with(&format!("/git/refs/heads/{own}")) {
                                if let Some(moved) = remote.moved_meanwhile.take() {
                                    remote.own = Some(moved);
                                    return reply(422, serde_json::json!({"message": "Update is not a fast forward"}));
                                }
                                remote.own = remote.own.map(|h| Held { behind: 0, ..h });
                            }
                            return reply(200, serde_json::json!({"ref": "r"}));
                        }
                        if method == axum::http::Method::PUT && body.contains("\"branch\":\"main\"") {
                            return reply(403, serde_json::json!({"message": "Protected branch update failed"}));
                        }
                        if method == axum::http::Method::PUT {
                            return reply(200, serde_json::json!({"content": {"sha": "abc123"}}));
                        }
                        reply(404, not_found)
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (format!("http://{addr}"), log, server)
        }

        const BASE: &str = "3333333333333333333333333333333333333333";

        /// T1: GitHub answers that another client changed the working branch
        /// between its classification and its preparation. The branch goes
        /// back through the classification against the SAME base tip, never
        /// taken as ready on a lookup alone:
        /// - missing, then created meanwhile and behind (the bot's 404, 422,
        ///   existing-behind sequence): fast-forwarded to the tip, then
        ///   written;
        /// - created meanwhile and merged: the next name;
        /// - created meanwhile and diverged with pending work: adopted;
        /// - behind, then moved before the fast-forward (the PATCH refused):
        ///   classified again, adopted as now pending.
        #[tokio::test]
        async fn a_working_branch_changed_meanwhile_is_classified_again_against_the_same_tip() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let behind = Held {
                ahead: 0,
                behind: 1,
                merged: false,
            };
            let merged = Held {
                ahead: 3,
                behind: 2,
                merged: true,
            };
            let diverged = Held {
                ahead: 2,
                behind: 1,
                merged: false,
            };
            let (_dir, file) = a_file();
            for (case, held, created, moved, written_to, fast_forwarded) in [
                (
                    "created meanwhile, behind",
                    None,
                    Some(behind),
                    None,
                    own.clone(),
                    true,
                ),
                (
                    "created meanwhile, merged",
                    None,
                    Some(merged),
                    None,
                    format!("{own}-2"),
                    false,
                ),
                (
                    "created meanwhile, pending",
                    None,
                    Some(diverged),
                    None,
                    own.clone(),
                    false,
                ),
                (
                    "fast-forward refused, now pending",
                    Some(behind),
                    None,
                    Some(diverged),
                    own.clone(),
                    false,
                ),
                (
                    "fast-forward refused, now merged",
                    Some(behind),
                    None,
                    Some(merged),
                    format!("{own}-2"),
                    false,
                ),
            ] {
                let (origin, log, server) = contested(own.clone(), held, created, moved).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                provider
                    .upload(&file, "/a.txt", None)
                    .await
                    .unwrap_or_else(|e| panic!("{case}: {e}"));
                let writes = log.lock().unwrap().clone();
                let put = writes
                    .iter()
                    .position(|w| {
                        w.starts_with("PUT ") && w.contains(&format!("\"branch\":\"{written_to}\""))
                    })
                    .unwrap_or_else(|| panic!("{case}: the write to {written_to}: {writes:?}"));
                let patches: Vec<usize> = writes
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| {
                        w.starts_with("PATCH ") && w.contains(&format!("/git/refs/heads/{own}"))
                    })
                    .map(|(n, _)| n)
                    .collect();
                if fast_forwarded {
                    let last = *patches
                        .last()
                        .unwrap_or_else(|| panic!("{case}: {writes:?}"));
                    assert!(
                        last < put && writes[last].contains(BASE),
                        "{case}: {writes:?}"
                    );
                    assert!(
                        writes[last].contains("\"force\":false"),
                        "{case}: {writes:?}"
                    );
                }
                if case.starts_with("fast-forward refused") {
                    assert_eq!(
                        patches.len(),
                        1,
                        "{case}: refused once, never forced: {writes:?}"
                    );
                } else if !fast_forwarded {
                    assert!(patches.is_empty(), "{case}: {writes:?}");
                }
                // Nothing went to a merged branch, and nothing was forced.
                if case.contains("merged") {
                    assert!(
                        !writes.iter().any(|w| w.starts_with("PUT ")
                            && w.contains(&format!("\"branch\":\"{own}\""))),
                        "{case}: {writes:?}"
                    );
                }
                assert!(
                    !writes.iter().any(|w| w.contains("\"force\":true")),
                    "{case}: {writes:?}"
                );
                server.abort();
            }
        }

        /// S2 (c): the branch deleted (or replaced, or merged) in the instant
        /// between the check and the PUT. The contents API takes no expected
        /// head, so this cannot be excluded; what holds is that the write
        /// fails alone: no other branch is created or written.
        #[tokio::test]
        async fn a_working_branch_gone_between_the_check_and_the_write_fails_that_write_only() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let (_dir, file) = a_file();
            let (origin, log, server) = scripted(
                own.clone(),
                true,
                (1, 0),
                false,
                (404, r#"{"message": "Branch not found"}"#),
            )
            .await;
            let mut provider = GitHubProvider::protected_for_test(origin);
            provider.write_mode = GitHubWriteMode::BranchWorkflow {
                branch: own.clone(),
            };
            assert!(provider.upload(&file, "/a.txt", None).await.is_err());
            let writes = log.lock().unwrap().clone();
            assert_eq!(writes.len(), 1, "{writes:?}");
            assert!(
                writes[0].starts_with("PUT ") && writes[0].contains(&own),
                "{writes:?}"
            );
            server.abort();
        }

        /// S2 (d): the fallback write landed but its answer is lost
        /// (unreadable): the session is poisoned all the same, and the next
        /// write sends nothing. A write refused by its answer leaves the
        /// session on the protected branch, unpoisoned.
        #[tokio::test]
        async fn a_fallback_write_whose_answer_is_lost_poisons_the_session() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let (_dir, file) = a_file();
            for (case, put_own, poisoned) in [
                ("lost answer", (200, "garbled, not json"), true),
                ("server error", (502, r#"{"message": "Bad gateway"}"#), true),
                // T4: the body stalls past the read timeout (the client
                // reports a 408 of its own).
                ("stalled answer", (200, "STALL"), true),
                // CodeRabbit 4573911774: a second attempt would be refused
                // because the first, answered 502, landed. There is none:
                // the 502 stands and the session is poisoned.
                ("server error, a retry refused", (502, "502_THEN_422"), true),
                ("refused", (422, r#"{"message": "Invalid request"}"#), false),
            ] {
                let (origin, log, server) =
                    scripted(own.clone(), false, (0, 0), false, put_own).await;
                let mut provider = GitHubProvider::protected_for_test(origin);
                provider.client.client = reqwest::Client::builder()
                    .read_timeout(std::time::Duration::from_millis(300))
                    .build()
                    .unwrap();
                assert!(
                    provider.upload(&file, "/a.txt", None).await.is_err(),
                    "{case}"
                );
                assert_eq!(provider.refuse_when_poisoned().is_err(), poisoned, "{case}");
                let own_writes = log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|w| {
                        w.starts_with("PUT ") && w.contains(&format!("\"branch\":\"{own}\""))
                    })
                    .count();
                assert_eq!(own_writes, 1, "{case}: the fallback write is sent once");
                if poisoned {
                    let before = log.lock().unwrap().len();
                    assert!(
                        provider.upload(&file, "/b.txt", None).await.is_err(),
                        "{case}"
                    );
                    assert_eq!(
                        log.lock().unwrap().len(),
                        before,
                        "{case}: nothing more sent"
                    );
                }
                server.abort();
            }
            // A dropped write (its future gone while it waits) poisons too.
            let poison = Arc::new(std::sync::atomic::AtomicBool::new(false));
            drop(PoisonUnlessRefused(Some(poison.clone())));
            assert!(poison.load(std::sync::atomic::Ordering::SeqCst));
            let poison = Arc::new(std::sync::atomic::AtomicBool::new(false));
            PoisonUnlessRefused(Some(poison.clone())).refused();
            assert!(!poison.load(std::sync::atomic::Ordering::SeqCst));
        }

        /// CodeRabbit 4573911765: a working branch a released version made
        /// (`aeroftp/<display name>/<base>`), with a commit its base lacks:
        /// the connect reports it by name, the session does not take it, and
        /// a refused write goes to the new branch, nothing to the old one.
        /// Merged with a merge commit, level, or absent: no report.
        #[tokio::test]
        async fn a_pending_branch_of_an_earlier_release_is_reported_and_never_written() {
            // The process-wide warning queue is one for every test of the run.
            let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let legacy = "aeroftp/alice-smith/main".to_string();
            let (_dir, file) = a_file();
            for (case, legacy_state, reported) in [
                ("pending", Some((1u64, 0u64)), true),
                ("merged with a merge commit", Some((0, 2)), false),
                ("level", Some((0, 0)), false),
                ("absent", None, false),
            ] {
                let log = Arc::new(Mutex::new(Vec::<String>::new()));
                let seen = log.clone();
                let (legacy_name, own_name) = (legacy.clone(), own.clone());
                let app = axum::Router::new().fallback(axum::routing::any(
                    move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                        let (seen, legacy, own) =
                            (seen.clone(), legacy_name.clone(), own_name.clone());
                        async move {
                            use axum::response::IntoResponse;
                            let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                            let reply = |status: u16, json: serde_json::Value| {
                                (
                                    axum::http::StatusCode::from_u16(status).unwrap(),
                                    axum::Json(json),
                                )
                                    .into_response()
                            };
                            seen.lock().unwrap().push(format!("{method} {path} {body}"));
                            let not_found = serde_json::json!({"message": "Not Found"});
                            if path.ends_with("/branches/main") {
                                return reply(
                                    200,
                                    serde_json::json!({
                                        "name": "main", "protected": true,
                                        "commit": {"sha": "0123456789abcdef0123456789abcdef01234567"}
                                    }),
                                );
                            }
                            if path.ends_with(&format!("/git/ref/heads/{legacy}")) {
                                return match legacy_state {
                                    Some(_) => reply(
                                        200,
                                        serde_json::json!({"ref": format!("refs/heads/{legacy}")}),
                                    ),
                                    None => reply(404, not_found),
                                };
                            }
                            if path.contains("/compare/") && path.ends_with(&legacy) {
                                let (ahead, behind) = legacy_state.unwrap();
                                return reply(
                                    200,
                                    serde_json::json!({"ahead_by": ahead, "behind_by": behind, "base_commit": {"sha": "base"}}),
                                );
                            }
                            if path.contains("/git/matching-refs/heads/") {
                                return reply(200, serde_json::json!([]));
                            }
                            if method == axum::http::Method::PUT
                                && body.contains("\"branch\":\"main\"")
                            {
                                return reply(
                                    403,
                                    serde_json::json!({"message": "Protected branch update failed"}),
                                );
                            }
                            if method == axum::http::Method::POST && path.ends_with("/git/refs") {
                                return reply(201, serde_json::json!({"ref": "r"}));
                            }
                            if method == axum::http::Method::PUT
                                && body.contains(&format!("\"branch\":\"{own}\""))
                            {
                                return reply(201, serde_json::json!({"content": {"sha": "abc123"}}));
                            }
                            reply(404, not_found)
                        }
                    },
                ));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
                provider.account_name = Some("Alice Smith".to_string());
                let _ = crate::providers::take_warnings();
                provider.start_on_existing_working_branch().await.unwrap();
                let warnings = crate::providers::take_warnings();
                assert_eq!(
                    warnings.iter().any(|w| w.contains(&legacy)),
                    reported,
                    "{case}: {warnings:?}"
                );
                // The warning names no destination: which working branch a
                // refused write goes to is chosen at that write (a merged
                // candidate is skipped, all merged means a refusal), so the
                // only branch it names is the legacy one.
                for warning in &warnings {
                    assert!(!warning.contains(&own), "{case}: {warning}");
                    assert_eq!(
                        warning.matches("aeroftp/").count(),
                        warning.matches(legacy.as_str()).count(),
                        "{case}: {warning}"
                    );
                }
                assert_eq!(
                    warnings.len(),
                    usize::from(reported),
                    "{case}: {warnings:?}"
                );
                assert_eq!(provider.working_branch(), None, "{case}: not adopted");
                provider.upload(&file, "/a.txt", None).await.unwrap();
                let sent = log.lock().unwrap().clone();
                assert!(
                    sent.iter()
                        .any(|w| w.starts_with("PUT ")
                            && w.contains(&format!("\"branch\":\"{own}\""))),
                    "{case}: the refused write went to the new branch: {sent:?}"
                );
                assert!(
                    !sent
                        .iter()
                        .any(|w| !w.starts_with("GET ") && w.contains(&legacy)),
                    "{case}: nothing written to the old branch: {sent:?}"
                );
                // Looked up by its exact name: one request, never a prefix.
                assert_eq!(
                    sent.iter()
                        .filter(|w| w.starts_with("GET ") && w.contains("/git/ref/heads/"))
                        .count(),
                    1,
                    "{case}: {sent:?}"
                );
                server.abort();
            }
        }

        /// S2 (a): a merged pull request on the second page of the lookup
        /// is found: 100 unmerged ones first, then the one merged at the tip.
        /// The branch is not adopted, and a refused write takes the next name.
        #[tokio::test]
        async fn a_merged_pull_request_beyond_the_first_page_is_found() {
            let own = GitHubProvider::workflow_branch_name("alice", "main");
            let mut pulls = vec![(false, "2222222222222222222222222222222222222222"); 100];
            pulls.push((true, TIP));
            let merged = Branch {
                ahead: 3,
                behind: 2,
                tip: TIP,
                pulls,
            };
            let (origin, log, server) = api_per_branch(vec![(own.clone(), merged)], 200).await;
            let mut provider = GitHubProvider::protected_for_test(origin);
            provider.start_on_existing_working_branch().await.unwrap();
            assert_eq!(provider.working_branch(), None);
            let (_dir, file) = a_file();
            provider.upload(&file, "/a.txt", None).await.unwrap();
            let writes = log.lock().unwrap().clone();
            assert!(
                writes.iter().any(
                    |w| w.starts_with("PUT ") && w.contains(&format!("\"branch\":\"{own}-2\""))
                ),
                "{writes:?}"
            );
            assert!(
                !writes
                    .iter()
                    .any(|w| w.contains(&format!("\"branch\":\"{own}\""))),
                "{writes:?}"
            );
            server.abort();
        }

        /// S2 (e): logins that sanitise alike (a GitHub App's `x[bot]` and a
        /// user `x-bot`) get different working branches on the same base,
        /// as two bases that sanitise alike do.
        #[test]
        fn logins_and_bases_that_sanitise_alike_get_different_working_branches() {
            let app = GitHubProvider::workflow_branch_name("x[bot]", "main");
            let user = GitHubProvider::workflow_branch_name("x-bot", "main");
            assert!(app.starts_with("aeroftp/x-bot/main-"), "{app}");
            assert!(user.starts_with("aeroftp/x-bot/main-"), "{user}");
            assert_ne!(app, user);
            assert_ne!(
                GitHubProvider::workflow_branch_name("alice", "release/x"),
                GitHubProvider::workflow_branch_name("alice", "release-x")
            );
        }

        /// S2 (b), the class: every tree write goes through the one check,
        /// and (CodeRabbit 4573911780) only after its method has answered a
        /// release path, which is not the tree (Q2): in every method holding
        /// the check, each `parse_virtual_path` comes before it. The methods
        /// that take no release path are named, so a new one is a decision.
        #[test]
        fn every_tree_write_checks_the_working_branch_first() {
            const CHECK: &str = "self.refuse_stale_write().await?";
            let method =
                regex::Regex::new(r"(?m)^    (?:pub(?:\([a-z]+\))? )?(?:async )?fn ([a-z_]+)")
                    .unwrap();
            let mut without_dispatch = Vec::new();
            for (file, source, writes) in [
                ("mod.rs", include_str!("mod.rs"), 7),
                ("repo_mode.rs", include_str!("repo_mode.rs"), 4),
            ] {
                let code = source.split("#[cfg(test)]\nmod tests").next().unwrap();
                assert_eq!(code.matches("self.refuse_when_poisoned()").count(), 0);
                assert_eq!(code.matches(CHECK).count(), writes, "{file}");
                let starts: Vec<(usize, &str)> = method
                    .captures_iter(code)
                    .map(|c| (c.get(0).unwrap().start(), c.get(1).unwrap().as_str()))
                    .collect();
                let mut checked = 0;
                for (n, (start, name)) in starts.iter().enumerate() {
                    let end = starts.get(n + 1).map_or(code.len(), |next| next.0);
                    let body = &code[*start..end];
                    let Some(check) = body.find(CHECK) else {
                        continue;
                    };
                    checked += body.matches(CHECK).count();
                    match body.rfind("parse_virtual_path") {
                        Some(dispatch) => assert!(
                            dispatch < check,
                            "{file} {name}: the check comes before the release dispatch"
                        ),
                        None => without_dispatch.push(format!("{file} {name}")),
                    }
                }
                assert_eq!(checked, writes, "{file}: every check is in a method");
            }
            without_dispatch.sort();
            assert_eq!(
                without_dispatch,
                [
                    "mod.rs batch_upload",
                    "repo_mode.rs delete_file",
                    "repo_mode.rs upload_file"
                ]
            );
        }

        /// CodeRabbit 4573911774, the class: a request that writes the tree,
        /// whichever client method sends it, is sent once when it is answered
        /// 5xx, and that 5xx is what the caller gets (the write may have
        /// landed). Any other request is retried once after a 5xx. (GraphQL
        /// goes to its fixed endpoint, not this mock; `writes_the_tree`
        /// classes it with the tree writes, pinned by the poison test.)
        #[tokio::test]
        async fn a_tree_write_answered_5xx_is_sent_once() {
            let log = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen = log.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let seen = seen.clone();
                    async move {
                        use axum::response::IntoResponse;
                        seen.lock()
                            .unwrap()
                            .push(format!("{method} {}", uri.path()));
                        (
                            axum::http::StatusCode::BAD_GATEWAY,
                            axum::Json(serde_json::json!({"message": "Bad gateway"})),
                        )
                            .into_response()
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
            let body = serde_json::json!({});
            let client = &mut provider.client;
            let sent = |log: &Arc<Mutex<Vec<String>>>| {
                let mut log = log.lock().unwrap();
                let n = log.len();
                log.clear();
                n
            };
            let put = client.put_json("/repos/o/r/contents/a.txt", &body).await;
            assert!(matches!(put, Err(GitHubError::ServerError(_))), "{put:?}");
            assert_eq!(sent(&log), 1, "put contents");
            let deleted = client.delete_json("/repos/o/r/contents/a.txt", &body).await;
            assert!(
                matches!(deleted, Err(GitHubError::ServerError(_))),
                "{deleted:?}"
            );
            assert_eq!(sent(&log), 1, "delete contents");
            let created = client
                .post_json::<serde_json::Value>("/repos/o/r/git/refs", &body)
                .await;
            assert!(
                matches!(created, Err(GitHubError::ServerError(_))),
                "{created:?}"
            );
            assert_eq!(sent(&log), 1, "create a ref");
            let moved = client
                .patch_json("/repos/o/r/git/refs/heads/x", &body)
                .await;
            assert!(
                matches!(moved, Err(GitHubError::ServerError(_))),
                "{moved:?}"
            );
            assert_eq!(sent(&log), 1, "move a ref");
            let blob = client
                .post_json::<serde_json::Value>("/repos/o/r/git/blobs", &body)
                .await;
            assert!(matches!(blob, Err(GitHubError::ServerError(_))), "{blob:?}");
            assert_eq!(sent(&log), 1, "create a blob");
            client
                .delete("/repos/o/r/git/refs/heads/x")
                .await
                .unwrap_err();
            assert_eq!(sent(&log), 1, "delete a ref");
            // Not the tree: retried once.
            client
                .post_json::<serde_json::Value>("/repos/o/r/pulls", &body)
                .await
                .unwrap_err();
            assert_eq!(sent(&log), 2, "a pull request");
            server.abort();
        }

        /// R1: a poisoned session refuses what writes the tree (contents,
        /// git data, GraphQL commits) before any request, and lets through
        /// what names its own branch or tag (a pull request, a release, a
        /// Pages build, an Actions run).
        #[tokio::test]
        async fn a_poisoned_session_refuses_tree_writes_only() {
            let (origin, log, server) = api(compared(0, 0)).await;
            let mut provider = GitHubProvider::protected_for_test(origin);
            provider
                .poison
                .store(true, std::sync::atomic::Ordering::SeqCst);
            for url in [
                "/repos/o/r/contents/a.txt",
                "/repos/o/r/git/refs/heads/x",
                "/graphql",
                // P6: the resource after an owner or a repository named
                // like one.
                "/repos/contents/git/contents/a.txt",
                "/repos/git/contents/git/refs/heads/x",
            ] {
                let refused = provider.client.put_json(url, &serde_json::json!({})).await;
                assert!(matches!(refused, Err(GitHubError::TargetChanged)), "{url}");
            }
            assert!(matches!(
                provider
                    .client
                    .graphql_raw(&serde_json::json!({"query": "x"}))
                    .await,
                Err(GitHubError::TargetChanged)
            ));
            assert!(log.lock().unwrap().is_empty());
            let allowed = [
                "/repos/o/r/pulls",
                "/repos/o/r/releases",
                "/repos/o/r/pages/builds",
                // P6: an owner or a repository named `contents`, `git` or
                // `graphql` is not the resource.
                "/repos/acme/git/releases",
                "/repos/contents/r/releases",
                "/repos/o/contents/releases",
                "/repos/git/graphql/pulls",
            ];
            for url in allowed {
                let _ = provider
                    .client
                    .post_json::<serde_json::Value>(url, &serde_json::json!({}))
                    .await;
            }
            let sent = log.lock().unwrap().clone();
            assert_eq!(sent.len(), allowed.len(), "{sent:?}");
            // The provider's own tree writes are refused before any request.
            assert!(matches!(
                provider.delete("/a.txt").await,
                Err(ProviderError::TargetChanged)
            ));
            assert!(matches!(
                provider
                    .batch_upload("m", &[("a.txt".into(), b"a".to_vec())], &[])
                    .await,
                Err(ProviderError::TargetChanged)
            ));
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.txt");
            std::fs::write(&file, b"a").unwrap();
            for refused in [
                provider
                    .upload(file.to_str().unwrap(), "/docs/a.txt", None)
                    .await,
                provider.rmdir("/docs").await,
                provider.rmdir_recursive("/docs").await,
                provider.delete_directory_recursive("/docs", None).await,
            ] {
                assert!(
                    matches!(refused, Err(ProviderError::TargetChanged)),
                    "{refused:?}"
                );
            }
            assert_eq!(log.lock().unwrap().len(), allowed.len());
            // Q2: a release (an asset uploaded or deleted, a tag deleted) is
            // not the tree: it reaches the API, whatever this mock answers.
            let releases = super::VIRTUAL_RELEASES_DIR;
            let release_operations = [
                provider
                    .upload(
                        file.to_str().unwrap(),
                        &format!("/{releases}/v1/a.txt"),
                        None,
                    )
                    .await,
                provider.delete(&format!("/{releases}/v1/a.txt")).await,
                provider.rmdir(&format!("/{releases}/v1")).await,
                provider.rmdir_recursive(&format!("/{releases}/v1")).await,
                // CodeRabbit 4573911780: the repository-mode recursive delete
                // answers a release as `rmdir_recursive` does.
                provider
                    .delete_directory_recursive(&format!("/{releases}/v1"), None)
                    .await,
                provider
                    .delete_directory_recursive(&format!("/{releases}/v1/a.txt"), None)
                    .await,
            ];
            // Each one looked its release up (a GET, which this mock answers
            // 404 and does not log): reached, not refused by the poison.
            for (n, outcome) in release_operations.iter().enumerate() {
                assert!(
                    !matches!(outcome, Err(ProviderError::TargetChanged)),
                    "release operation {n}: {outcome:?}"
                );
            }
            // A release path these methods do not take is answered as such,
            // not refused as a tree write.
            for (n, outcome) in [
                provider.mkdir(&format!("/{releases}/v2")).await,
                provider
                    .create_directory(&format!("/{releases}/v2"), None)
                    .await,
                provider
                    .rename(&format!("/{releases}/v1"), &format!("/{releases}/v3"))
                    .await,
            ]
            .iter()
            .enumerate()
            {
                assert!(
                    matches!(outcome, Err(ProviderError::NotSupported(_))),
                    "release path {n}: {outcome:?}"
                );
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn probe_contract_github_directory_metadata_is_not_a_parse_error() {
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(axum::routing::get(|uri: axum::http::Uri| async move {
            if uri.path().ends_with("/missing") {
                (axum::http::StatusCode::NOT_FOUND, axum::Json(serde_json::json!({"message":"Not Found"}))).into_response()
            } else if uri.path().ends_with("/denied") {
                (axum::http::StatusCode::FORBIDDEN, axum::Json(serde_json::json!({"message":"Forbidden"}))).into_response()
            } else if uri.path().ends_with("/file") {
                axum::Json(serde_json::json!({"name":"file","path":"file","type":"file","sha":"s","size":3})).into_response()
            } else { axum::Json(serde_json::json!([])).into_response() }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config("o/r", None, Some("/"))).unwrap(),
        )
        .unwrap();
        provider.connected = true;
        provider.client.api_origin_override = Some(format!("http://{addr}"));
        assert!(provider.stat("/dir").await.unwrap().is_dir);
        assert!(provider.stat("/").await.unwrap().is_dir);
        assert!(!provider.stat("/file").await.unwrap().is_dir);
        assert!(!provider.exists("/missing").await.unwrap());
        assert!(provider.exists("/denied").await.is_err());
        server.abort();
    }

    /// #1506 row 164: a spent primary quota is read from
    /// `x-ratelimit-remaining: 0`, whatever the message says; a 403 without
    /// it stays a permission refusal.
    #[tokio::test]
    async fn a_spent_quota_is_read_from_the_header_not_the_message() {
        use axum::response::IntoResponse;
        let app =
            axum::Router::new().fallback(axum::routing::get(|uri: axum::http::Uri| async move {
                let message = if uri.path().ends_with("/secondary") {
                    "You have exceeded a secondary rate limit"
                } else {
                    "Kontingent für API-Anfragen erschöpft"
                };
                // GitHub answers a spent primary quota with 403 or 429.
                let status = if uri.path().ends_with("/spent429") {
                    axum::http::StatusCode::TOO_MANY_REQUESTS
                } else {
                    axum::http::StatusCode::FORBIDDEN
                };
                let mut response = (
                    status,
                    axum::Json(serde_json::json!({ "message": message })),
                )
                    .into_response();
                let remaining =
                    if uri.path().ends_with("/spent") || uri.path().ends_with("/spent429") {
                        Some("0")
                    } else if uri.path().ends_with("/secondary") {
                        Some("4999")
                    } else {
                        None
                    };
                if let Some(remaining) = remaining {
                    response.headers_mut().insert(
                        "x-ratelimit-remaining",
                        axum::http::HeaderValue::from_static(remaining),
                    );
                }
                response
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config("o/r", None, Some("/"))).unwrap(),
        )
        .unwrap();
        provider.client.api_origin_override = Some(format!("http://{addr}"));
        let base = provider.client.api_base();
        let spent = provider
            .client
            .get_json::<serde_json::Value>(&format!("{base}/spent"))
            .await;
        let refused = provider
            .client
            .get_json::<serde_json::Value>(&format!("{base}/refused"))
            .await;
        // A 429 with the quota spent is the primary limit too (CodeRabbit,
        // #1520). `execute` directly: the retry wrapper waits on a 429.
        let spent429_request = provider
            .client
            .request(reqwest::Method::GET, &format!("http://{addr}/spent429"));
        let spent429 = provider.client.execute(spent429_request, None).await;
        assert!(
            matches!(spent429, Err(GitHubError::PrimaryRateLimit { .. })),
            "{:?}",
            spent429.err()
        );
        // Quota left and "rate limit" in the message: the secondary limit,
        // retried after a wait (Greptile, #1520). `execute` directly, since
        // `get_json` would sleep for the retry.
        let secondary_request = provider
            .client
            .request(reqwest::Method::GET, &format!("http://{addr}/secondary"));
        let secondary = provider.client.execute(secondary_request, None).await;
        server.abort();
        assert!(
            matches!(secondary, Err(GitHubError::SecondaryRateLimit { .. })),
            "{:?}",
            secondary.err()
        );
        assert!(
            matches!(spent, Err(GitHubError::PrimaryRateLimit { .. })),
            "{spent:?}"
        );
        assert!(
            matches!(refused, Err(GitHubError::InsufficientPermissions(_))),
            "{refused:?}"
        );
    }

    /// #1506 row 164: a branch that appears between the lookup and the
    /// create (422 from git/refs) is found by a second lookup, not by the
    /// message, and goes back to the classification (T1); a 422 for any
    /// other reason still fails.
    #[tokio::test]
    async fn a_branch_created_meanwhile_is_found_again_not_read_from_the_refusal() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        // The second lookup: the branch is there; it is not (404, the refusal
        // stands); it fails otherwise (401, that failure reaches the caller,
        // CodeRabbit #1520).
        for (second, expect_ok) in [("found", true), ("absent", false), ("unauthorized", false)] {
            let lookups = Arc::new(AtomicUsize::new(0));
            let seen = lookups.clone();
            let app = axum::Router::new().fallback(axum::routing::any(
                move |method: axum::http::Method, uri: axum::http::Uri| {
                    let seen = seen.clone();
                    async move {
                        if method == axum::http::Method::POST && uri.path().ends_with("/git/refs") {
                            return (
                                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                                axum::Json(
                                    serde_json::json!({"message": "Riferimento già esistente"}),
                                ),
                            )
                                .into_response();
                        }
                        if uri.path().contains("/branches/") {
                            let n = seen.fetch_add(1, Ordering::SeqCst);
                            if n > 0 && second == "found" {
                                return axum::Json(serde_json::json!({
                                    "name": "aeroftp/u/main", "protected": false,
                                    "commit": {"sha": "0123456789abcdef0123456789abcdef01234567"}
                                }))
                                .into_response();
                            }
                            if n > 0 && second == "unauthorized" {
                                return (
                                    axum::http::StatusCode::UNAUTHORIZED,
                                    axum::Json(serde_json::json!({"message": "Bad credentials"})),
                                )
                                    .into_response();
                            }
                        }
                        (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(serde_json::json!({"message": "Not Found"})),
                        )
                            .into_response()
                    }
                },
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut provider = GitHubProvider::new(
                GitHubConfig::from_provider_config(&provider_config("o/r", None, Some("/")))
                    .unwrap(),
            )
            .unwrap();
            provider.connected = true;
            provider.client.api_origin_override = Some(format!("http://{addr}"));
            // The lookup that found the branch missing came before the
            // create, in the walk (T1): this one is the one after the 422.
            lookups.store(1, Ordering::SeqCst);
            let outcome = provider
                .create_branch_at("aeroftp/u/main", "0123456789abcdef0123456789abcdef01234567")
                .await;
            // Found again: not created by us, so classified again (T1).
            if second == "found" {
                assert!(matches!(outcome, Ok(false)), "{outcome:?}");
            }
            server.abort();
            assert_eq!(outcome.is_ok(), expect_ok, "{second}: {outcome:?}");
            if second == "unauthorized" {
                assert!(
                    matches!(outcome, Err(ProviderError::AuthenticationFailed(_))),
                    "the lookup's own failure, not the 422: {outcome:?}"
                );
            }
            assert_eq!(
                lookups.load(Ordering::SeqCst),
                2,
                "one lookup before, one after the 422"
            );
        }
    }

    /// The folder of a search reads as `list` reads it: a relative one from the
    /// current folder and `..` resolved, whether or not the tree came whole.
    #[tokio::test]
    async fn a_search_reads_its_folder_as_a_listing_does() {
        let app = axum::Router::new().fallback(axum::routing::get(|| async {
            let tree: Vec<_> = ["a.txt", "docs/a.txt", "src/a.txt", "src/docs/a.txt"]
                .iter()
                .map(
                    |path| serde_json::json!({"path": path, "type": "blob", "sha": "s", "size": 1}),
                )
                .collect();
            axum::Json(serde_json::json!({"tree": tree, "truncated": false}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config("o/r", None, Some("/src")))
                .unwrap(),
        )
        .unwrap();
        provider.connected = true;
        provider.client.api_origin_override = Some(format!("http://{addr}"));
        for (folder, expected) in [
            (".", &["/src/a.txt", "/src/docs/a.txt"][..]),
            ("docs", &["/src/docs/a.txt"][..]),
            ("docs/../docs", &["/src/docs/a.txt"][..]),
            ("/docs", &["/docs/a.txt"][..]),
            (
                "/",
                &["/a.txt", "/docs/a.txt", "/src/a.txt", "/src/docs/a.txt"][..],
            ),
        ] {
            let mut found: Vec<String> = provider
                .find(folder, "a.txt")
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.path)
                .collect();
            found.sort();
            assert_eq!(found, expected, "{folder}");
        }
        server.abort();
    }

    /// A tree too large for one answer is walked, and the walk follows the
    /// paths the listing gives, from any current folder.
    #[tokio::test]
    async fn a_walked_search_follows_the_listing_from_the_current_folder() {
        let entry = |name: &str, path: &str, kind: &str| serde_json::json!({"name": name, "path": path, "type": kind, "sha": "s", "size": 1});
        let src = serde_json::json!([
            entry("a.txt", "src/a.txt", "file"),
            entry("docs", "src/docs", "dir")
        ]);
        let docs = serde_json::json!([entry("a.txt", "src/docs/a.txt", "file")]);
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let (src, docs) = (src.clone(), docs.clone());
            async move {
                use axum::response::IntoResponse;
                if uri.path().contains("/git/trees/") {
                    axum::Json(serde_json::json!({"tree": [], "truncated": true})).into_response()
                } else if uri.path().ends_with("/contents/src") {
                    axum::Json(src).into_response()
                } else if uri.path().ends_with("/contents/src/docs") {
                    axum::Json(docs).into_response()
                } else {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config("o/r", None, Some("/src")))
                .unwrap(),
        )
        .unwrap();
        provider.connected = true;
        provider.client.api_origin_override = Some(format!("http://{addr}"));
        let mut found: Vec<String> = provider
            .find(".", "a.txt")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        found.sort();
        assert_eq!(found, ["/src/a.txt", "/src/docs/a.txt"]);
        server.abort();
    }

    #[tokio::test]
    async fn probe_contract_github_full_contents_page_does_not_prove_absence() {
        let app = axum::Router::new().fallback(axum::routing::get(|| async {
            let items: Vec<_> = (0..1000).map(|i| serde_json::json!({"name":format!("f{i}"),"path":format!("f{i}"),"type":"file","sha":"s","size":1})).collect();
            axum::Json(serde_json::json!(items))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config("o/r", None, Some("/"))).unwrap(),
        )
        .unwrap();
        provider.connected = true;
        provider.client.api_origin_override = Some(format!("http://{addr}"));
        let outcome = provider.list("/").await;
        server.abort();
        assert!(
            matches!(&outcome, Err(ProviderError::Other(m)) if m.contains("1000-entry cap")),
            "a full capped page is incomplete"
        );
    }
    use super::*;

    fn provider_config(
        host: &str,
        branch: Option<&str>,
        initial_path: Option<&str>,
    ) -> ProviderConfig {
        let mut extra = HashMap::new();
        if let Some(branch_name) = branch {
            extra.insert("branch".to_string(), branch_name.to_string());
        }
        ProviderConfig {
            name: "GitHub test".to_string(),
            provider_type: ProviderType::GitHub,
            host: host.to_string(),
            port: Some(443),
            username: None,
            password: Some("token".to_string()),
            initial_path: initial_path.map(|path| path.to_string()),
            extra,
        }
    }

    #[test]
    fn github_identity_models_deserialize_stable_ids() {
        let user: GitHubUser = serde_json::from_value(serde_json::json!({
            "id": 123,
            "login": "alice",
            "email": "alice@example.test",
            "name": "Alice"
        }))
        .unwrap();
        assert_eq!(user.id, Some(123));
        let repo: GitHubRepo = serde_json::from_value(serde_json::json!({
            "id": 456,
            "full_name": "o/r",
            "private": false,
            "default_branch": "main",
            "size": 1
        }))
        .unwrap();
        assert_eq!(repo.id, Some(456));
    }

    async fn connect_with_api_user(
        user_status: u16,
        user: serde_json::Value,
        repo: serde_json::Value,
    ) -> (
        GitHubProvider,
        Result<(), ProviderError>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let (user, repo) = (user.clone(), repo.clone());
            async move {
                if uri.path().ends_with("/user") {
                    return (
                        axum::http::StatusCode::from_u16(user_status).unwrap(),
                        axum::Json(user),
                    )
                        .into_response();
                }
                if uri.path().ends_with("/repos/o/r") {
                    return axum::Json(repo).into_response();
                }
                (
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({"message": "Not Found"})),
                )
                    .into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = provider_config("o/r", Some("main"), Some("/"));
        let mut provider =
            GitHubProvider::new(GitHubConfig::from_provider_config(&config).unwrap()).unwrap();
        provider.client.api_origin_override = Some(origin);
        let outcome = provider.connect().await;
        (provider, outcome, server)
    }

    #[tokio::test]
    async fn github_connect_requires_stable_ids_except_for_installation_tokens() {
        let repo = || {
            serde_json::json!({
                "id": 456,
                "full_name": "o/r",
                "private": false,
                "default_branch": "main",
                "size": 1,
                "permissions": {"push": false, "pull": true, "admin": false}
            })
        };
        let user = || {
            serde_json::json!({
                "id": 123,
                "login": "alice",
                "email": "shared@example.test",
                "name": "Alice"
            })
        };

        let (provider, outcome, server) = connect_with_api_user(200, user(), repo()).await;
        outcome.unwrap();
        assert_eq!(
            provider.sync_namespace_identity(),
            Some(serde_json::json!(["github", 123, 456, "main"]).to_string())
        );
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some(serde_json::json!(["github", 123]).to_string().as_str())
        );
        assert_eq!(
            provider.endpoint_identity().account,
            serde_json::json!(["github", 123]).to_string()
        );
        server.abort();

        let (provider, outcome, server) = connect_with_api_user(401, user(), repo()).await;
        outcome.unwrap();
        let installation_identity = provider.sync_namespace_identity().unwrap();
        assert_eq!(
            installation_identity,
            serde_json::json!(["github", "installation", 456, "main"]).to_string()
        );
        assert!(!installation_identity.contains("aeroftp[bot]"));
        assert!(provider.durable_account_identity().is_none());
        assert_eq!(
            provider.endpoint_identity().account,
            "aeroftp[bot]@users.noreply.github.com"
        );
        server.abort();

        let (other, outcome, server) = connect_with_api_user(401, user(), repo()).await;
        outcome.unwrap();
        assert_eq!(
            installation_identity,
            other.sync_namespace_identity().unwrap()
        );
        assert!(other.durable_account_identity().is_none());
        server.abort();

        let mut other_repo = repo();
        other_repo["id"] = serde_json::json!(789);
        let (other, outcome, server) = connect_with_api_user(401, user(), other_repo).await;
        outcome.unwrap();
        assert_ne!(
            installation_identity,
            other.sync_namespace_identity().unwrap()
        );
        server.abort();

        let (provider, outcome, server) = connect_with_api_user(
            200,
            serde_json::json!({"login": "alice", "email": "shared@example.test"}),
            repo(),
        )
        .await;
        assert!(matches!(outcome, Err(ProviderError::ParseError(_))));
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.account_email().is_none());
        server.abort();

        let mut without_repo_id = repo();
        without_repo_id.as_object_mut().unwrap().remove("id");
        let (provider, outcome, server) = connect_with_api_user(200, user(), without_repo_id).await;
        assert!(matches!(outcome, Err(ProviderError::ParseError(_))));
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.account_email().is_none());
        assert!(provider.endpoint_identity().account.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn github_sync_identity_uses_stable_user_and_repo_ids_not_email() {
        let config = provider_config("o/r", Some("main"), Some("/"));
        let mut provider =
            GitHubProvider::connected_for_test(&config, "shared@example.test", "main");
        let initial = provider.sync_namespace_identity().unwrap();
        assert!(!initial.contains("shared@example.test"));
        assert_eq!(
            GitHubProvider::connected_for_test(&config, "shared@example.test", "main")
                .sync_namespace_identity()
                .as_deref(),
            Some(initial.as_str())
        );
        let develop = GitHubProvider::connected_for_test(
            &provider_config("o/r", Some("develop"), Some("/")),
            "shared@example.test",
            "main",
        );
        assert_ne!(develop.sync_namespace_identity().unwrap(), initial);
        assert_eq!(
            develop.endpoint_identity().account,
            provider.endpoint_identity().account
        );

        provider.account_email = Some("renamed@example.test".into());
        assert_eq!(provider.sync_namespace_identity().unwrap(), initial);
        provider.account_id = provider.account_id.map(|id| id + 1);
        assert_ne!(provider.sync_namespace_identity().unwrap(), initial);

        let mut installation = GitHubProvider::connected_for_test(
            &config,
            "aeroftp[bot]@users.noreply.github.com",
            "main",
        );
        installation.account_id = None;
        let installation_identity = installation.sync_namespace_identity().unwrap();
        assert!(!installation_identity.contains("aeroftp[bot]"));
        installation.account_email = Some("renamed@example.test".into());
        assert_eq!(
            installation.sync_namespace_identity().unwrap(),
            installation_identity
        );

        installation.disconnect().await.unwrap();
        assert!(installation.sync_namespace_identity().is_none());
        assert!(installation.account_id.is_none());
        assert!(installation.repo_id.is_none());
    }

    /// The Contents API creates a file only where there is none, so there is no
    /// one-step replace. The answer is no, so the callers that need one (CLI
    /// `edit`, MCP `remote_edit`, the crypt marker paths) refuse before they
    /// write.
    #[tokio::test]
    async fn github_does_not_claim_an_atomic_replace() {
        let mut p = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config("o/r", None, Some("/"))).unwrap(),
        )
        .unwrap();
        assert!(!p.supports_atomic_replace().await.unwrap());
        assert!(!p.replace_sets_aside());
    }

    /// The Contents API has no rename: download, upload, delete. Onto its
    /// own path that read the file and then failed to create it again. It is
    /// a no-op everywhere else, and here no request is made at all (the
    /// provider is not even connected).
    #[tokio::test]
    async fn a_rename_onto_its_own_path_makes_no_request() {
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                None,
                Some("/"),
            ))
            .unwrap(),
        )
        .unwrap();
        provider
            .rename("/docs/a.md", "/docs/a.md")
            .await
            .expect("a no-op");
    }

    #[test]
    fn test_config_extracts_branch_from_host_suffix() {
        let config = GitHubConfig::from_provider_config(&provider_config(
            "axpnet/aeroftp-test-playground@main",
            None,
            Some("/"),
        ))
        .unwrap();
        assert_eq!(config.owner, "axpnet");
        assert_eq!(config.repo, "aeroftp-test-playground");
        assert_eq!(config.branch, "main");
    }

    #[test]
    fn test_new_normalizes_root_initial_path() {
        let provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                None,
                Some("/"),
            ))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(provider.current_path, "");
    }

    #[test]
    fn test_resolve_path_honors_absolute_paths() {
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                Some("main"),
                Some("/docs"),
            ))
            .unwrap(),
        )
        .unwrap();
        provider.current_path = "docs/guides".to_string();
        assert_eq!(provider.resolve_path("/README.md"), "README.md");
        assert_eq!(provider.resolve_path("guide.md"), "docs/guides/guide.md");
    }

    /// The tag `workflow_branch_name` appends: the first 16 hex digits of
    /// the SHA-256 of the lowercased login, a NUL and the exact base name.
    fn base_tag(login: &str, base: &str) -> String {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(login.to_ascii_lowercase().as_bytes());
        hasher.update([0]);
        hasher.update(base.as_bytes());
        hasher
            .finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn test_workflow_branch_name_is_stable_and_sanitized() {
        assert_eq!(
            GitHubProvider::workflow_branch_name("AxPNet", "release/2026.03"),
            format!(
                "aeroftp/axpnet/release-2026.03-{}",
                base_tag("AxPNet", "release/2026.03")
            )
        );
        assert_eq!(base_tag("alice", "main").len(), 16);
    }

    /// P7, P8: one working branch per authenticated login and EXACT base.
    /// The login decides (same login in another case: the same account),
    /// never the display name; bases that sanitise alike stay apart; an
    /// installation token has its own.
    #[test]
    fn a_working_branch_is_the_logins_and_the_exact_bases() {
        let name = GitHubProvider::workflow_branch_name;
        assert_eq!(name("Alice", "main"), name("alice", "main"));
        assert_ne!(name("alice", "main"), name("bob", "main"));
        let bases = [
            name("alice", "release/x"),
            name("alice", "release-x"),
            name("alice", "Release-X"),
        ];
        assert_ne!(bases[0], bases[1]);
        assert_ne!(bases[1], bases[2]);
        assert_ne!(bases[0], bases[2]);
        assert!(bases
            .iter()
            .all(|b| b.starts_with("aeroftp/alice/release-x-")));
        assert_eq!(
            name("aeroftp[bot]", "main"),
            format!(
                "aeroftp/aeroftp-bot/main-{}",
                base_tag("aeroftp[bot]", "main")
            )
        );
        // Two accounts with the same display name, or none: their logins.
        let config = provider_config("o/r", Some("main"), Some("/"));
        let mut alice = GitHubProvider::connected_for_test(&config, "alice", "main");
        let mut bob = GitHubProvider::connected_for_test(&config, "bob", "main");
        for display in [Some("Same Name".to_string()), None] {
            alice.account_name = display.clone();
            bob.account_name = display;
            assert_ne!(
                alice.own_working_branch().unwrap(),
                bob.own_working_branch().unwrap()
            );
            assert_eq!(alice.own_working_branch().unwrap(), name("alice", "main"));
        }
        // Before connect there is no login, so no working branch.
        let fresh =
            GitHubProvider::new(GitHubConfig::from_provider_config(&config).unwrap()).unwrap();
        assert!(matches!(
            fresh.own_working_branch(),
            Err(ProviderError::NotConnected)
        ));
    }

    #[test]
    fn test_content_branch_uses_working_branch_when_available() {
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                Some("main"),
                Some("/"),
            ))
            .unwrap(),
        )
        .unwrap();
        provider.write_mode = GitHubWriteMode::BranchWorkflow {
            branch: "aeroftp/tester/main".to_string(),
        };

        assert_eq!(provider.active_branch(), "main");
        assert_eq!(provider.content_branch(), "aeroftp/tester/main");
    }

    #[test]
    fn test_parse_virtual_release_paths() {
        let provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                Some("main"),
                Some("/"),
            ))
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            provider.parse_virtual_path("/.github-releases"),
            Some(GitHubVirtualPath::ReleasesRoot)
        );
        assert_eq!(
            provider.parse_virtual_path("/.github-releases/v1.0.0"),
            Some(GitHubVirtualPath::ReleaseTag("v1.0.0".to_string()))
        );
        assert_eq!(
            provider.parse_virtual_path("/.github-releases/v1.0.0/app.deb"),
            Some(GitHubVirtualPath::ReleaseAsset {
                tag: "v1.0.0".to_string(),
                asset_name: "app.deb".to_string(),
            })
        );
    }

    // W4: Write mode detection tests
    #[test]
    fn test_write_mode_direct_allows_content_branch() {
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                Some("main"),
                Some("/"),
            ))
            .unwrap(),
        )
        .unwrap();
        provider.write_mode = GitHubWriteMode::DirectWrite;
        assert_eq!(provider.content_branch(), "main");
    }

    #[test]
    fn test_write_mode_branch_workflow_uses_working_branch() {
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                Some("main"),
                Some("/"),
            ))
            .unwrap(),
        )
        .unwrap();
        provider.write_mode = GitHubWriteMode::BranchWorkflow {
            branch: "aeroftp/tester/main".to_string(),
        };
        assert_eq!(provider.content_branch(), "aeroftp/tester/main");
        assert_eq!(provider.active_branch(), "main");
    }

    #[test]
    fn test_write_mode_readonly_preserves_branch() {
        let mut provider = GitHubProvider::new(
            GitHubConfig::from_provider_config(&provider_config(
                "axpnet/aeroftp-test-playground",
                Some("develop"),
                Some("/"),
            ))
            .unwrap(),
        )
        .unwrap();
        provider.write_mode = GitHubWriteMode::ReadOnly {
            reason: "No push access".to_string(),
        };
        assert_eq!(provider.active_branch(), "develop");
        assert_eq!(provider.content_branch(), "develop");
    }

    // W4: Branch sanitization edge cases
    #[test]
    fn test_workflow_branch_sanitizes_special_chars() {
        assert_eq!(
            GitHubProvider::workflow_branch_name("user@email", "feat/new thing!"),
            format!(
                "aeroftp/user-email/feat-new-thing-{}",
                base_tag("user@email", "feat/new thing!")
            )
        );
    }

    #[test]
    fn test_workflow_branch_preserves_consecutive_hyphens() {
        // The sanitizer replaces invalid chars with hyphens but does not collapse
        // consecutive valid chars. Hyphens are valid in branch names.
        assert_eq!(
            GitHubProvider::workflow_branch_name("user", "release---v2"),
            format!(
                "aeroftp/user/release---v2-{}",
                base_tag("user", "release---v2")
            )
        );
    }

    // W4: Path normalization edge cases
    #[test]
    fn test_normalise_path_traversal() {
        assert_eq!(
            GitHubProvider::normalise_path("src/../README.md"),
            "README.md"
        );
        assert_eq!(GitHubProvider::normalise_path("/a/b/../c"), "a/c");
    }

    #[test]
    fn test_normalise_path_double_slash() {
        assert_eq!(
            GitHubProvider::normalise_path("//src//main.rs"),
            "src/main.rs"
        );
    }

    #[test]
    fn test_normalise_path_above_root() {
        assert_eq!(
            GitHubProvider::normalise_path("../../etc/passwd"),
            "etc/passwd"
        );
    }

    /// T4: only a refusal the server sent for the request disarms the
    /// fallback's poison guard; a timeout (the client's own 408), a lost
    /// answer, a 5xx and every local error keep it armed. `listed` names
    /// every variant: one added later fails to compile here until its row is
    /// written, as it does in `proves_not_written`.
    #[test]
    fn only_a_refusal_the_server_sent_disarms_the_poison() {
        use GitHubError as E;
        fn listed(e: &GitHubError) {
            match e {
                E::TargetChanged
                | E::Unauthorized
                | E::TokenExpired
                | E::InsufficientPermissions(_)
                | E::PermissionDenied(_)
                | E::RepoNotFound
                | E::BranchNotFound(_)
                | E::PathNotFound(_)
                | E::NotFound(_)
                | E::ProtectedBranch(_)
                | E::RequiredPullRequest
                | E::StaleObject { .. }
                | E::DuplicateAsset(_)
                | E::ReleaseNotFound(_)
                | E::PrimaryRateLimit { .. }
                | E::SecondaryRateLimit { .. }
                | E::NetworkError(_)
                | E::ApiError { .. }
                | E::ServerError(_)
                | E::FileTooLarge { .. }
                | E::PayloadTooLarge(_)
                | E::GraphQLError { .. }
                | E::ParseError(_)
                | E::InvalidInput(_)
                | E::Unprocessable(_) => {}
            }
        }
        let x = || "x".to_string();
        let api = |status| E::ApiError {
            status,
            message: x(),
        };
        let table = [
            (E::Unauthorized, true),
            (E::TokenExpired, true),
            (E::InsufficientPermissions(x()), true),
            (E::ProtectedBranch(x()), true),
            (E::RequiredPullRequest, true),
            (E::RepoNotFound, true),
            (E::PathNotFound(x()), true),
            (
                E::StaleObject {
                    path: x(),
                    expected_sha: x(),
                },
                true,
            ),
            (E::DuplicateAsset(x()), true),
            (E::FileTooLarge { size: 1, max: 1 }, true),
            (E::Unprocessable(x()), true),
            (E::PrimaryRateLimit { reset_at: 0 }, true),
            (E::SecondaryRateLimit { retry_after: 1 }, true),
            (api(400), true),
            (api(404), true),
            (api(422), true),
            (api(408), false),
            (api(500), false),
            (api(302), false),
            (E::TargetChanged, false),
            (E::PermissionDenied(x()), false),
            (E::BranchNotFound(x()), false),
            (E::NotFound(x()), false),
            (E::ReleaseNotFound(x()), false),
            (E::NetworkError(x()), false),
            (E::ServerError(x()), false),
            (E::PayloadTooLarge(x()), false),
            (
                E::GraphQLError {
                    error_type: x(),
                    message: x(),
                },
                false,
            ),
            (E::ParseError(x()), false),
            (E::InvalidInput(x()), false),
        ];
        for (error, refused) in &table {
            listed(error);
            assert_eq!(proves_not_written(error), *refused, "{error:?}");
        }
    }

    /// S3a: a session on its working branch reads the branch it writes.
    /// `main` and the working branch `work` hold different versions of
    /// `a.txt` (their SHA and body name the branch; `main`'s tree lacks the
    /// file). The repo-mode listing, stat and download, the update's SHA,
    /// and `find` all get the working branch's.
    #[tokio::test]
    async fn a_session_on_its_working_branch_reads_that_branch() {
        use std::sync::{Arc, Mutex};
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                let seen = seen.clone();
                async move {
                    use axum::response::IntoResponse;
                    let path = urlencoding::decode(uri.path()).unwrap().into_owned();
                    let query = urlencoding::decode(uri.query().unwrap_or(""))
                        .unwrap()
                        .into_owned();
                    let json = |v: serde_json::Value| axum::Json(v).into_response();
                    if method != axum::http::Method::GET {
                        seen.lock().unwrap().push(format!("{method} {path} {body}"));
                        return json(serde_json::json!({"content": {"sha": "new"}}));
                    }
                    let file = |b: &str| {
                        serde_json::json!({
                            "name": "a.txt", "path": "a.txt", "type": "file", "size": 12,
                            "sha": format!("sha-{b}"), "content": null, "html_url": null,
                            "download_url": format!("https://raw.githubusercontent.com/o/r/{b}/a.txt"),
                        })
                    };
                    let branch = query
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("ref="))
                        .map(str::to_string);
                    match (path.as_str(), branch) {
                        ("/repos/o/r/contents/a.txt", Some(b)) => return json(file(&b)),
                        ("/repos/o/r/contents" | "/repos/o/r/contents/", Some(b)) => {
                            return json(serde_json::json!([file(&b)]))
                        }
                        _ => {}
                    }
                    // The working branch is pending: every write checks it.
                    if path.contains("/compare/") {
                        return json(serde_json::json!({"ahead_by": 1, "behind_by": 0}));
                    }
                    if let Some(b) = path.strip_prefix("/repos/o/r/git/trees/") {
                        let tree = if b == "main" {
                            serde_json::json!([])
                        } else {
                            serde_json::json!([{
                                "path": "a.txt", "mode": "100644", "type": "blob",
                                "size": 12, "sha": format!("sha-{b}"),
                            }])
                        };
                        return json(serde_json::json!({"sha": "t", "truncated": false, "tree": tree}));
                    }
                    if let Some(rest) = path.strip_prefix("/o/r/") {
                        let b = rest.rsplit_once('/').map(|(b, _)| b).unwrap_or("");
                        return format!("content-{b}").into_response();
                    }
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        axum::Json(serde_json::json!({"message": "Not Found"})),
                    )
                        .into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitHubProvider::protected_for_test(format!("http://{addr}"));
        provider.write_mode = GitHubWriteMode::BranchWorkflow {
            branch: "work".to_string(),
        };
        let sha = |entry: &RemoteEntry| entry.metadata.get("sha").cloned();

        let listed = provider.list_contents("/").await.unwrap();
        assert_eq!(
            listed.iter().map(sha).collect::<Vec<_>>(),
            [Some("sha-work".to_string())]
        );
        provider.sha_cache.clear();
        let stat = provider.stat_file("/a.txt").await.unwrap();
        assert_eq!(sha(&stat).as_deref(), Some("sha-work"));
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("a.txt");
        provider
            .download_file("/a.txt", local.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "content-work");
        let found = provider.find("/", "a.txt").await.unwrap();
        assert_eq!(
            found.len(),
            1,
            "find reads the working branch's tree: {found:?}"
        );

        // The update of an existing file names the working branch's SHA.
        provider.sha_cache.clear();
        std::fs::write(&local, b"new body").unwrap();
        provider
            .upload_file(local.to_str().unwrap(), "/a.txt", Some("update"))
            .await
            .unwrap();
        let writes = log.lock().unwrap().clone();
        assert!(
            writes.iter().any(|w| w.starts_with("PUT ")
                && w.contains("\"sha\":\"sha-work\"")
                && w.contains("\"branch\":\"work\"")),
            "{writes:?}"
        );
        assert!(!writes.iter().any(|w| w.contains("sha-main")), "{writes:?}");
        server.abort();
    }

    /// S3a, the class: a content read never names the base branch. In
    /// repository mode nothing reads `self.branch` or `active_branch()`; in
    /// the provider, `active_branch()` is read only where the base itself is
    /// meant (its protection, the pull requests into it, the working
    /// branch's name and classification, the session summary), and
    /// `self.branch` only where the configured branch is defined.
    #[test]
    fn a_content_read_never_names_the_base_branch() {
        /// The functions of `source`, its tests left out, whose code names
        /// `needle`.
        fn functions_naming(source: &str, needle: &str) -> std::collections::BTreeSet<String> {
            let code = source.split("#[cfg(test)]\nmod tests").next().unwrap();
            let mut current = String::new();
            let mut found = std::collections::BTreeSet::new();
            for line in code.lines() {
                let text = line.trim_start();
                if text.starts_with("//") {
                    continue;
                }
                if let Some((_, after)) = text.split_once("fn ") {
                    if text.starts_with("fn ")
                        || text.starts_with("pub")
                        || text.starts_with("async ")
                    {
                        current = after.split(['(', '<']).next().unwrap_or("").to_string();
                    }
                }
                // `needle` as a whole name: `self.branch_api_url` is not
                // `self.branch`.
                let named = line.match_indices(needle).any(|(at, _)| {
                    !line[at + needle.len()..]
                        .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                });
                if named {
                    found.insert(current.clone());
                }
            }
            found
        }
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        let repo_mode = include_str!("repo_mode.rs");
        assert_eq!(functions_naming(repo_mode, "self.branch"), set(&[]));
        assert_eq!(functions_naming(repo_mode, "active_branch()"), set(&[]));
        let provider = include_str!("mod.rs");
        assert_eq!(
            functions_naming(provider, "self.branch"),
            set(&["active_branch", "connect", "fmt"])
        );
        assert_eq!(
            functions_naming(provider, "active_branch()"),
            set(&ACTIVE_BRANCH_READERS)
        );
    }

    /// Where the provider reads the base branch, and why: see
    /// `a_content_read_never_names_the_base_branch`. A new entry is a
    /// reader of the base; anything that reads content uses
    /// `content_branch()`.
    const ACTIVE_BRANCH_READERS: [&str; 12] = [
        // Its protection and the write mode it gives.
        "connect",
        "encoded_branch_for_path",
        // The branch content is read from when no working branch is active.
        "content_branch",
        // Pull requests into the base, the merged one looked up by name.
        "merged_in_session",
        "create_pull_request",
        "ensure_pull_request",
        // The working branch's name, and the base it is compared with at
        // connect, before every write (S2 b) and at the fallback (whose tip
        // `upload` reads, S3b).
        "own_working_branch",
        // The name the released versions gave it, reported, never written
        // (CodeRabbit 4573911765).
        "legacy_working_branch_name",
        "refuse_stale_write",
        "start_on_existing_working_branch",
        "upload",
        // The session summary names both.
        "server_info",
    ];
}
