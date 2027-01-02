//! GitLab Storage Provider
//!
//! Browse repository contents via the GitLab REST API v4.
//! Supports both gitlab.com and self-hosted instances.
//!
//! Key differences from GitHub provider:
//! - Auth: `PRIVATE-TOKEN` header (not Bearer)
//! - API base: configurable (self-hosted support)
//! - Batch commit: native REST endpoint (no GraphQL needed)
//! - Pagination: `x-next-page` header (not Link header)

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

mod client;
mod model;

use self::client::GitLabHttpClient;
use self::model::*;
use crate::providers::HttpResultExt;

use super::{ProviderConfig, ProviderError, ProviderType, RemoteEntry, StorageProvider};
use async_trait::async_trait;
use secrecy::SecretString;

/// Configuration for connecting to a GitLab repository.
#[derive(Debug, Clone)]
pub struct GitLabConfig {
    /// Personal/Project access token.
    pub token: String,
    /// API base URL (e.g. `https://gitlab.com/api/v4`).
    pub api_base: String,
    /// Project ID (numeric) or URL-encoded path (e.g. `group%2Fproject`).
    pub project_path: String,
    /// Branch to browse (empty = default branch).
    pub branch: String,
    /// Initial path within the repo.
    pub initial_path: Option<String>,
    /// Accept invalid/self-signed TLS certificates (for self-hosted instances).
    pub accept_invalid_certs: bool,
}

impl GitLabConfig {
    /// Build a [`GitLabConfig`] from the generic [`ProviderConfig`].
    ///
    /// Expects:
    /// - `host`: `"owner/repo"`, `"gitlab.com/owner/repo"`, or `"self-hosted.com/owner/repo"`
    /// - `password`: the access token
    /// - `extra["branch"]`: optional branch override
    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let token = config.password.clone().ok_or_else(|| {
            ProviderError::InvalidConfig("GitLab access token is required".into())
        })?;

        let host = config.host.trim().to_string();

        // Determine API base and project path from the host field.
        // Supported formats:
        //   "owner/repo"                    -> gitlab.com, project = owner/repo
        //   "gitlab.com/owner/repo"         -> gitlab.com, project = owner/repo
        //   "self-hosted.com/owner/repo"    -> self-hosted, project = owner/repo
        //   "https://gitlab.example.com/group/subgroup/project"
        let (api_base, project_path) = parse_host_field(&host)?;

        // Optional branch from extra or host@branch syntax
        let (clean_project, host_branch) = match project_path.rsplit_once('@') {
            Some((proj, branch)) if !proj.is_empty() && !branch.is_empty() => {
                (proj.to_string(), Some(branch.to_string()))
            }
            _ => (project_path, None),
        };

        let branch = config
            .extra
            .get("branch")
            .cloned()
            .or(host_branch)
            .unwrap_or_default();

        let accept_invalid_certs = config
            .extra
            .get("verify_cert")
            .map(|v| v == "false")
            .unwrap_or(false);

        Ok(Self {
            token,
            api_base,
            project_path: clean_project,
            branch,
            initial_path: config.initial_path.clone(),
            accept_invalid_certs,
        })
    }
}

/// Parse the host field into (api_base, project_path).
fn parse_host_field(host: &str) -> Result<(String, String), ProviderError> {
    // The scheme is stripped case-insensitively, as the connection form does:
    // `HTTPS://git.example.com/...` must name the same instance as the
    // lowercase form, never a host read out of the scheme itself.
    let stripped = match host.get(..8) {
        Some(prefix) if prefix.eq_ignore_ascii_case("https://") => &host[8..],
        _ => match host.get(..7) {
            Some(prefix) if prefix.eq_ignore_ascii_case("http://") => &host[7..],
            _ => host,
        },
    };

    // Split into domain and path parts
    let (domain, path) = match stripped.split_once('/') {
        Some((d, p)) => (d, p.trim_matches('/')),
        None => {
            return Err(ProviderError::InvalidConfig(
                "Host must be 'owner/repo' or 'gitlab.example.com/owner/repo'".into(),
            ));
        }
    };

    if path.is_empty() {
        return Err(ProviderError::InvalidConfig(
            "Project path is required (e.g. 'owner/repo')".into(),
        ));
    }

    match instance_authority(domain)? {
        Some(authority) => Ok((format!("https://{authority}/api/v4"), path.to_string())),
        // "owner/repo" format: domain is actually the owner
        None => Ok((
            "https://gitlab.com/api/v4".to_string(),
            format!("{}/{}", domain, path),
        )),
    }
}

/// The instance a host field's first segment names, as the `host[:port]`
/// authority its API is reached on, or `None` when the segment is a project
/// owner on gitlab.com (`owner/repo`). A segment names an instance when it
/// holds a dot (`git.example.com`), is `localhost`, carries a port
/// (`gitlab:8443`) or is an IP address (`10.0.0.5`, `[::1]:8443`): an owner
/// name is none of these, so the token goes to the server the segment names
/// and never to gitlab.com instead. A segment that names an instance but is
/// not a valid address is refused rather than read as an owner.
pub(crate) fn instance_authority(segment: &str) -> Result<Option<String>, ProviderError> {
    let marked = segment.contains(['.', ':', '[']) || segment.eq_ignore_ascii_case("localhost");
    if !marked {
        return Ok(None);
    }
    // A refused segment can carry credentials (`user:password@host`), and a
    // secret must never reach an error message, so the answer is fixed.
    let invalid =
        || ProviderError::InvalidConfig("GitLab host is not a valid instance address".into());
    if segment.contains(['@', '?', '#', '\\']) {
        return Err(invalid());
    }
    let url = url::Url::parse(&format!("https://{segment}/")).map_err(|_| invalid())?;
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(invalid)?;
    Ok(Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }))
}

/// URL-encode a project path for GitLab API.
/// `group/project` → `group%2Fproject`
fn encode_project_path(path: &str) -> String {
    path.replace('/', "%2F")
}

/// URL-encode a file path for the files API.
/// `src/main.rs` → `src%2Fmain.rs`
fn encode_file_path(path: &str) -> String {
    path.replace('/', "%2F")
}

/// GitLab storage provider implementing [`StorageProvider`].
pub struct GitLabProvider {
    client: GitLabHttpClient,
    project_path: String,
    project_id: Option<u64>,
    branch: String,
    current_path: String,
    connected: bool,
    account_name: Option<String>,
    account_email: Option<String>,
    account_id: Option<u64>,
    default_branch: String,
    project_visibility: String,
    repo_size: Option<u64>,
    can_push: bool,
}

impl std::fmt::Debug for GitLabProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitLabProvider")
            .field("project_path", &self.project_path)
            .field("branch", &self.branch)
            .field("current_path", &self.current_path)
            .field("connected", &self.connected)
            .finish()
    }
}

impl GitLabProvider {
    /// Create a new provider from a parsed config.
    pub fn new(config: GitLabConfig) -> Result<Self, ProviderError> {
        let token = SecretString::from(config.token);
        let current_path = normalise_path(config.initial_path.as_deref().unwrap_or(""));

        Ok(Self {
            client: GitLabHttpClient::new(token, config.api_base, config.accept_invalid_certs)?,
            project_path: config.project_path,
            project_id: None,
            branch: config.branch,
            current_path,
            connected: false,
            account_name: None,
            account_email: None,
            account_id: None,
            default_branch: String::from("main"),
            project_visibility: String::new(),
            repo_size: None,
            can_push: false,
        })
    }

    // ── Public accessors for Tauri commands ──────────────────────────

    /// Project path (e.g. "group/project").
    pub fn project_path(&self) -> &str {
        &self.project_path
    }

    /// Whether the repository is private.
    pub fn is_private(&self) -> bool {
        self.project_visibility == "private"
    }

    /// Whether the user has push access.
    pub fn can_push(&self) -> bool {
        self.can_push
    }

    /// The active branch.
    pub fn active_branch_name(&self) -> &str {
        self.active_branch()
    }

    /// The default branch of the project.
    pub fn default_branch_name(&self) -> &str {
        &self.default_branch
    }

    /// List all branches.
    pub async fn list_branches(&mut self) -> Result<Vec<model::GitLabBranch>, ProviderError> {
        let path = format!("{}/repository/branches", self.project_api());
        self.client.get_paginated(&path, 100).await
    }

    /// Project API base path: `/projects/{encoded_id}`
    fn project_api(&self) -> String {
        if let Some(id) = self.project_id {
            format!("/projects/{}", id)
        } else {
            format!("/projects/{}", encode_project_path(&self.project_path))
        }
    }

    /// The active branch for browsing.
    fn active_branch(&self) -> &str {
        if self.branch.is_empty() {
            &self.default_branch
        } else {
            &self.branch
        }
    }

    /// Resolve a path relative to current_path.
    fn resolve_path(&self, path: &str) -> String {
        let p = normalise_path(path);
        // Normalization removes leading slashes, so decide whether the
        // caller supplied an absolute path before using the normalized form.
        if path.starts_with('/') {
            p
        } else if p.is_empty() {
            self.current_path.clone()
        } else if self.current_path.is_empty() {
            p
        } else {
            normalise_path(&format!("{}/{}", self.current_path, p))
        }
    }

    // ── Releases ────────────────────────────────────────────────────

    /// List all releases.
    pub async fn list_releases(&mut self) -> Result<Vec<model::GitLabRelease>, ProviderError> {
        log::info!("GitLab: listing releases for {}", self.project_path);
        let path = format!("{}/releases", self.project_api());
        let releases: Vec<model::GitLabRelease> = self.client.get_paginated(&path, 100).await?;
        log::info!("GitLab: found {} releases", releases.len());
        Ok(releases)
    }

    /// Create a release.
    pub async fn create_release(
        &mut self,
        tag: &str,
        name: &str,
        description: &str,
    ) -> Result<model::GitLabRelease, ProviderError> {
        log::info!(
            "GitLab: creating release '{}' (tag: {}) on branch '{}'",
            name,
            tag,
            self.active_branch()
        );
        let body = serde_json::json!({
            "tag_name": tag,
            "name": name,
            "description": description,
            "ref": self.active_branch(),
        });
        let path = format!("{}/releases", self.project_api());
        let release = self.client.post_json(&path, &body).await?;
        log::info!("GitLab: release '{}' created successfully", tag);
        Ok(release)
    }

    /// Delete a release (preserves the git tag).
    pub async fn delete_release(&mut self, tag: &str) -> Result<(), ProviderError> {
        log::info!("GitLab: deleting release '{}'", tag);
        let path = format!(
            "{}/releases/{}",
            self.project_api(),
            urlencoding::encode(tag),
        );
        self.client.delete(&path).await?;
        log::info!("GitLab: release '{}' deleted", tag);
        Ok(())
    }

    /// List asset links for a release.
    pub async fn list_release_links(
        &mut self,
        tag: &str,
    ) -> Result<Vec<model::GitLabReleaseLink>, ProviderError> {
        log::info!("GitLab: listing asset links for release '{}'", tag);
        let path = format!(
            "{}/releases/{}/assets/links",
            self.project_api(),
            urlencoding::encode(tag),
        );
        let links: Vec<model::GitLabReleaseLink> = self.client.get_paginated(&path, 100).await?;
        log::info!(
            "GitLab: found {} asset links for release '{}'",
            links.len(),
            tag
        );
        Ok(links)
    }

    /// Upload a file as release asset via Generic Packages, then link it.
    ///
    /// `link_type` values: "other" (default), "package", "image", "runbook".
    pub async fn upload_release_asset(
        &mut self,
        tag: &str,
        local_path: &str,
        asset_name: &str,
        link_type: Option<&str>,
    ) -> Result<model::GitLabReleaseLink, ProviderError> {
        let bytes = tokio::fs::read(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Failed to read file: {}", e)))?;

        let content_type = mime_guess::from_path(asset_name)
            .first_or_octet_stream()
            .to_string();

        // Determine link_type: explicit > auto-detect from extension > "other"
        let resolved_type = link_type.unwrap_or_else(|| {
            let lower = asset_name.to_lowercase();
            if lower.ends_with(".deb")
                || lower.ends_with(".rpm")
                || lower.ends_with(".msi")
                || lower.ends_with(".exe")
                || lower.ends_with(".dmg")
                || lower.ends_with(".pkg")
                || lower.ends_with(".snap")
                || lower.ends_with(".flatpak")
                || lower.ends_with(".appimage")
                || lower.ends_with(".whl")
                || lower.ends_with(".gem")
                || lower.ends_with(".nupkg")
                || lower.ends_with(".zip")
                || lower.ends_with(".tar.gz")
                || lower.ends_with(".tar.bz2")
                || lower.ends_with(".tar.xz")
                || lower.ends_with(".tar.zst")
                || lower.ends_with(".7z")
                || lower.ends_with(".rar")
                || lower.ends_with(".jar")
                || lower.ends_with(".apk")
                || lower.ends_with(".aab")
                || lower.ends_with(".ipa")
            {
                "package"
            } else if lower.ends_with(".png")
                || lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".gif")
                || lower.ends_with(".svg")
                || lower.ends_with(".webp")
                || lower.ends_with(".ico")
                || lower.ends_with(".bmp")
                || lower.ends_with(".iso")
                || lower.ends_with(".img")
                || lower.ends_with(".qcow2")
                || lower.ends_with(".vmdk")
                || lower.ends_with(".ova")
                || lower.ends_with(".vhd")
                || lower.ends_with(".vhdx")
            {
                "image"
            } else {
                "other"
            }
        });

        log::info!(
            "GitLab: uploading release asset '{}' to tag '{}' (type: {}, size: {} bytes)",
            asset_name,
            tag,
            resolved_type,
            bytes.len()
        );

        // Step 1: Upload to Generic Packages
        let pkg_path = format!(
            "{}/packages/generic/release-assets/{}/{}",
            self.project_api(),
            urlencoding::encode(tag),
            urlencoding::encode(asset_name),
        );
        self.client
            .put_bytes(&pkg_path, bytes, &content_type)
            .await?;

        // Use the API download URL which works for both public and private projects
        let download_url = format!(
            "{}{}/packages/generic/release-assets/{}/{}",
            self.client.api_base(),
            self.project_api(),
            urlencoding::encode(tag),
            urlencoding::encode(asset_name),
        );

        // Step 2: Link to release
        let link_body = serde_json::json!({
            "name": asset_name,
            "url": download_url,
            "link_type": resolved_type,
        });
        let link_path = format!(
            "{}/releases/{}/assets/links",
            self.project_api(),
            urlencoding::encode(tag),
        );
        self.client.post_json(&link_path, &link_body).await
    }

    /// Delete a release asset link.
    pub async fn delete_release_link(
        &mut self,
        tag: &str,
        link_id: u64,
    ) -> Result<(), ProviderError> {
        log::info!(
            "GitLab: deleting asset link {} from release '{}'",
            link_id,
            tag
        );
        let path = format!(
            "{}/releases/{}/assets/links/{}",
            self.project_api(),
            urlencoding::encode(tag),
            link_id,
        );
        self.client.delete(&path).await?;
        log::info!(
            "GitLab: asset link {} deleted from release '{}'",
            link_id,
            tag
        );
        Ok(())
    }

    /// Download a release asset to a local file with authentication.
    pub async fn download_release_asset(
        &mut self,
        url: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        log::info!("GitLab: downloading release asset to '{}'", local_path);
        let resp = self.client.get_raw_response(url).await?;
        let bytes = resp
            .bytes()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(format!("Download failed: {}", e)))?;
        super::atomic_write::write_whole(local_path, &bytes)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Failed to write file: {}", e)))?;
        log::info!(
            "GitLab: asset downloaded ({} bytes) to '{}'",
            bytes.len(),
            local_path
        );
        Ok(())
    }

    // ── Merge Requests ─────────────────────────────────────────────

    /// Create a merge request (or return existing one).
    pub async fn create_merge_request(
        &mut self,
        title: &str,
        body: &str,
    ) -> Result<String, ProviderError> {
        let source = self.active_branch().to_string();
        let target = self.default_branch.clone();

        if source == target {
            return Err(ProviderError::Other(
                "Cannot create merge request: source and target branch are the same. Switch to a different branch first.".into(),
            ));
        }

        log::info!(
            "GitLab: creating merge request '{}' ({} -> {})",
            title,
            source,
            target
        );

        // Check for existing open MR with same source branch
        let search_path = format!(
            "{}/merge_requests?state=opened&source_branch={}",
            self.project_api(),
            urlencoding::encode(&source),
        );
        let existing: Vec<model::GitLabMergeRequest> =
            self.client.get_json(&search_path).await.unwrap_or_default();

        if let Some(mr) = existing.first() {
            log::info!("GitLab: found existing MR {}", mr.web_url);
            return Ok(mr.web_url.clone());
        }

        // Create new MR
        let mr_body = serde_json::json!({
            "source_branch": source,
            "target_branch": target,
            "title": title,
            "description": body,
            "remove_source_branch": true,
        });
        let mr_path = format!("{}/merge_requests", self.project_api());
        let mr: model::GitLabMergeRequest = self.client.post_json(&mr_path, &mr_body).await?;
        log::info!("GitLab: merge request created: {}", mr.web_url);
        Ok(mr.web_url)
    }

    // ── Web URLs ───────────────────────────────────────────────────

    /// Build web URL for a file or directory on GitLab.
    pub fn web_url(&self, path: &str, is_dir: bool) -> String {
        let base = self.client.api_base().replace("/api/v4", "");
        let kind = if is_dir { "tree" } else { "blob" };
        let clean = path.trim_matches('/');
        if clean.is_empty() {
            format!("{}/{}", base, self.project_path)
        } else {
            // Encode branch (may contain /) and path segments for valid browser URL
            let encoded_branch = urlencoding::encode(self.active_branch());
            let encoded_path = clean
                .split('/')
                .map(|seg| urlencoding::encode(seg).into_owned())
                .collect::<Vec<_>>()
                .join("/");
            format!(
                "{}/{}/-/{}/{}/{}",
                base, self.project_path, kind, encoded_branch, encoded_path,
            )
        }
    }

    /// A session on the project `group/project` of the API at `api_origin`,
    /// as `connect` leaves it, without the network.
    #[cfg(test)]
    pub(crate) fn connected_for_test(api_origin: String) -> Self {
        let mut provider = Self::new(GitLabConfig {
            token: "synthetic".into(),
            api_base: format!("{api_origin}/api/v4"),
            project_path: "group/project".into(),
            branch: "main".into(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        provider.connected = true;
        provider
    }

    /// Build a commit with batch actions (public for Tauri commands).
    pub async fn commit_actions_pub(
        &mut self,
        message: &str,
        actions: Vec<serde_json::Value>,
    ) -> Result<GitLabCommit, ProviderError> {
        self.commit_actions(message, actions).await
    }

    /// Build a commit with batch actions.
    async fn commit_actions(
        &mut self,
        message: &str,
        actions: Vec<serde_json::Value>,
    ) -> Result<GitLabCommit, ProviderError> {
        log::info!(
            "GitLab: committing {} actions on branch '{}': {}",
            actions.len(),
            self.active_branch(),
            message
        );
        let body = serde_json::json!({
            "branch": self.active_branch(),
            "commit_message": message,
            "actions": actions,
        });
        let path = format!("{}/repository/commits", self.project_api());
        let commit: GitLabCommit = self.client.post_json(&path, &body).await?;
        log::info!("GitLab: commit {} created successfully", commit.id);
        Ok(commit)
    }
}

/// Normalise a path: strip leading/trailing slashes, collapse duplicates.
fn normalise_path(p: &str) -> String {
    let trimmed = p.trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        String::new()
    } else {
        trimmed.to_string()
    }
}

#[async_trait]
impl StorageProvider for GitLabProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::GitLab
    }

    fn display_name(&self) -> String {
        format!("GitLab ({})", self.project_path)
    }

    fn account_email(&self) -> Option<String> {
        self.account_email.clone()
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        let mut endpoint = crate::transfer_dag::EndpointIdentity::new(
            self.provider_type().to_string(),
            self.client.api_base(),
            self.account_email().unwrap_or_default(),
        );
        if let Some(identity) = self.durable_account_identity() {
            endpoint.account = identity;
        }
        endpoint
    }

    fn durable_account_identity(&self) -> Option<String> {
        self.account_id
            .filter(|_| self.connected)
            .map(|account_id| serde_json::json!(["gitlab", account_id]).to_string())
    }

    /// The account, the project and the branch the listing reads (the
    /// configured branch or the project's default one resolved at connect).
    /// Another branch of the same project is another tree, so a sync index
    /// of one never serves the other as a baseline.
    fn sync_namespace_identity(&self) -> Option<String> {
        let branch = self.active_branch();
        (self.connected && !branch.is_empty() && self.project_id.is_some()).then(|| {
            let account = self
                .account_id
                .map(serde_json::Value::from)
                .unwrap_or_else(|| serde_json::Value::String("project-token".into()));
            serde_json::json!(["gitlab", account, self.project_id, branch]).to_string()
        })
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        self.project_id = None;
        // 1. Validate token: GET /user
        let account_email = match self.client.get_json::<GitLabUser>("/user").await {
            Ok(user) => {
                self.account_id = Some(user.id.ok_or_else(|| {
                    ProviderError::ParseError("GitLab /user response missing id".into())
                })?);
                self.account_name = user.name.clone().or(Some(user.username.clone()));
                user.email
                    .clone()
                    .or(Some(format!("{}@gitlab", user.username)))
            }
            Err(ProviderError::AuthenticationFailed(_)) => {
                // Project access tokens return a bot user, still works
                self.account_name = Some("GitLab Token".to_string());
                None
            }
            Err(e) => return Err(e),
        };

        // 2. Resolve project: GET /projects/:id
        let project_url = format!("/projects/{}", encode_project_path(&self.project_path));
        let project: GitLabProject = self.client.get_json(&project_url).await?;

        self.project_id = Some(project.id);
        self.default_branch = project.default_branch.unwrap_or_else(|| "main".to_string());
        self.project_visibility = project.visibility;
        self.repo_size = project.repository_size;

        // If no branch was specified, use the project default
        if self.branch.is_empty() {
            self.branch = self.default_branch.clone();
        }

        // 3. Check write access via branch info
        let branch_url = format!(
            "{}/repository/branches/{}",
            self.project_api(),
            urlencoding::encode(self.active_branch()),
        );
        match self.client.get_json::<GitLabBranch>(&branch_url).await {
            Ok(branch_info) => {
                self.can_push = branch_info.can_push;
            }
            Err(_) => {
                // Conservative: don't assume write access if we can't verify
                self.can_push = false;
                log::warn!("GitLab: could not verify branch permissions, defaulting to read-only");
            }
        }

        self.account_email = account_email;
        self.connected = true;

        log::info!(
            "GitLab: connected to {} (branch: {}, visibility: {}, can_push: {})",
            self.project_path,
            self.active_branch(),
            self.project_visibility,
            self.can_push,
        );

        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.project_id = None;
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

        let tree_path = if resolved.is_empty() {
            format!(
                "{}/repository/tree?ref={}",
                self.project_api(),
                urlencoding::encode(self.active_branch()),
            )
        } else {
            format!(
                "{}/repository/tree?ref={}&path={}",
                self.project_api(),
                urlencoding::encode(self.active_branch()),
                urlencoding::encode(&resolved),
            )
        };

        let items: Vec<GitLabTreeEntry> = self.client.get_paginated(&tree_path, 100).await?;

        let entries = items
            .iter()
            .map(|item| {
                let is_dir = item.entry_type == "tree";
                let entry_path = if resolved.is_empty() {
                    item.name.clone()
                } else {
                    format!("{}/{}", resolved, item.name)
                };

                RemoteEntry {
                    name: item.name.clone(),
                    path: entry_path,
                    is_dir,
                    size: 0, // Tree API doesn't return sizes
                    modified: None,
                    permissions: None,
                    owner: self.account_name.clone(),
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: Default::default(),
                }
            })
            .collect();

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

        if resolved.is_empty() {
            self.current_path = String::new();
            return Ok(());
        }

        // Handle ".." navigation
        if path == ".." {
            return self.cd_up().await;
        }

        // Verify directory exists by listing it
        let tree_path = format!(
            "{}/repository/tree?ref={}&path={}&per_page=1",
            self.project_api(),
            urlencoding::encode(self.active_branch()),
            urlencoding::encode(&resolved),
        );
        self.client
            .get_json::<Vec<GitLabTreeEntry>>(&tree_path)
            .await?;

        self.current_path = resolved;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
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
        let encoded = encode_file_path(&resolved);

        let url = format!(
            "{}/repository/files/{}/raw?ref={}",
            self.project_api(),
            encoded,
            urlencoding::encode(self.active_branch()),
        );

        let resp = self.client.get_raw_response(&url).await?;
        let total_size = resp.content_length().unwrap_or(0);

        let bytes = resp
            .bytes()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(format!("Download failed: {}", e)))?;

        if let Some(ref progress) = on_progress {
            progress(total_size, total_size);
        }

        super::atomic_write::write_whole(local_path, &bytes)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Failed to write file: {}", e)))?;

        Ok(())
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(remote_path);
        let encoded = encode_file_path(&resolved);

        let url = format!(
            "{}/repository/files/{}/raw?ref={}",
            self.project_api(),
            encoded,
            urlencoding::encode(self.active_branch()),
        );

        self.client.get_raw_bytes(&url).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(remote_path);

        let data = tokio::fs::read(local_path).await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to read local file: {}", e))
        })?;
        let content_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &data);

        // Check if file exists to determine create vs update action
        let encoded = encode_file_path(&resolved);
        let file_url = format!(
            "{}/repository/files/{}?ref={}",
            self.project_api(),
            encoded,
            urlencoding::encode(self.active_branch()),
        );
        let action = if self.client.exists(&file_url).await? {
            "update"
        } else {
            "create"
        };

        let file_name = std::path::Path::new(&resolved)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| resolved.clone());

        self.commit_actions(
            &super::commit_message::or_else(|| format!("Upload {} via AeroFTP", file_name)),
            vec![serde_json::json!({
                "action": action,
                "file_path": resolved,
                "content": content_b64,
                "encoding": "base64",
            })],
        )
        .await?;

        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let gitkeep_path = format!("{}/.gitkeep", resolved);

        self.commit_actions(
            &super::commit_message::or_else(|| {
                format!("Create directory {} via AeroFTP", resolved)
            }),
            vec![serde_json::json!({
                "action": "create",
                "file_path": gitkeep_path,
                "content": "",
            })],
        )
        .await?;

        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);

        self.commit_actions(
            &super::commit_message::or_else(|| format!("Delete {} via AeroFTP", resolved)),
            vec![serde_json::json!({
                "action": "delete",
                "file_path": resolved,
            })],
        )
        .await?;

        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        self.refuse_non_empty_dir(path).await?;
        // GitLab: delete all files in the directory
        self.rmdir_recursive(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);

        // List all files recursively
        let tree_path = format!(
            "{}/repository/tree?ref={}&path={}&recursive=true&per_page=100",
            self.project_api(),
            urlencoding::encode(self.active_branch()),
            urlencoding::encode(&resolved),
        );
        let items: Vec<GitLabTreeEntry> = self.client.get_paginated(&tree_path, 100).await?;

        // The commit deletes every path the tree lists: each must be under
        // the folder before any is sent, or the commit deletes another
        // folder's files with it.
        let prefix = if resolved.is_empty() {
            String::new()
        } else {
            format!("{resolved}/")
        };
        let blobs = crate::sync_core::keys_under_prefix(
            &prefix,
            items
                .into_iter()
                .filter(|item| item.entry_type == "blob")
                .map(|item| item.path)
                .collect(),
            "delete",
        )?;
        let delete_actions: Vec<serde_json::Value> = blobs
            .iter()
            .map(|path| {
                serde_json::json!({
                    "action": "delete",
                    "file_path": path,
                })
            })
            .collect();

        if delete_actions.is_empty() {
            return Err(ProviderError::NotFound(format!(
                "Directory '{}' is empty or does not exist",
                resolved
            )));
        }

        self.commit_actions(
            &super::commit_message::or_else(|| {
                format!("Delete directory {} via AeroFTP", resolved)
            }),
            delete_actions,
        )
        .await?;

        Ok(())
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved_from = self.resolve_path(from);
        let resolved_to = self.resolve_path(to);
        if resolved_from == resolved_to {
            return Ok(());
        }

        // GitLab refuses a move onto an existing path (400, AlreadyExists).
        self.commit_actions(
            &format!("Rename {} to {} via AeroFTP", resolved_from, resolved_to),
            vec![serde_json::json!({
                "action": "move",
                "file_path": resolved_to,
                "previous_path": resolved_from,
            })],
        )
        .await?;

        Ok(())
    }

    /// No: a commit that moves a file onto an existing path is refused, so
    /// there is no one-step replace, and the callers that need one refuse
    /// before they write anything (a staged temporary would be a commit).
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        if !self.connected {
            return Err(ProviderError::NotConnected);
        }
        let resolved = self.resolve_path(path);
        let encoded = encode_file_path(&resolved);

        let file_url = format!(
            "{}/repository/files/{}?ref={}",
            self.project_api(),
            encoded,
            urlencoding::encode(self.active_branch()),
        );

        if resolved.is_empty() {
            self.list("/").await?;
            return Ok(RemoteEntry::directory("/".into(), "/".into()));
        }
        let file_info: GitLabFileInfo = match self.client.get_json(&file_url).await {
            Ok(file) => file,
            Err(ProviderError::NotFound(_)) => {
                let (parent, name) = resolved.rsplit_once('/').unwrap_or(("", &resolved));
                // `resolved` is already relative to the repository root:
                // list its parent as an absolute path, so the working
                // folder of a session that did `cd` is not joined again.
                let entries = self.list(&format!("/{parent}")).await?;
                return match entries.into_iter().find(|entry| entry.name == name) {
                    Some(entry) if entry.is_dir => Ok(entry),
                    Some(_) => Err(ProviderError::ParseError(format!(
                        "GitLab lists {resolved} but its file metadata is unavailable"
                    ))),
                    None => Err(ProviderError::NotFound(resolved)),
                };
            }
            Err(error) => return Err(error),
        };

        let name = std::path::Path::new(&resolved)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| resolved.clone());

        Ok(RemoteEntry {
            name,
            path: resolved,
            is_dir: false,
            size: file_info.size,
            modified: None,
            permissions: None,
            owner: self.account_name.clone(),
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: Default::default(),
        })
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        let entry = self.stat(path).await?;
        Ok(entry.size)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Ok(()) // REST API: no persistent connection
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        let mut info = format!(
            "GitLab Repository: {}\nBranch: {}\nVisibility: {}",
            self.project_path,
            self.active_branch(),
            self.project_visibility,
        );
        if let Some(size) = self.repo_size {
            info.push_str(&format!("\nRepository Size: {} bytes", size));
        }
        info.push_str(&format!("\nWrite Access: {}", self.can_push));
        if let Some(ref name) = self.account_name {
            info.push_str(&format!("\nAuthenticated as: {}", name));
        }
        Ok(info)
    }

    fn supports_chmod(&self) -> bool {
        false
    }

    fn supports_symlinks(&self) -> bool {
        false
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T09): intentionally NotSupported
        // by design on GitLab.
        //
        // The GitLab Repository Files API
        // (`POST/PUT /projects/{id}/repository/files/{path}?ref=…`)
        // takes the file payload as a Base64-encoded string field
        // inside the JSON request body alongside the commit metadata
        // (commit_message, author_email, branch). There is no
        // documented chunked append/commit endpoint, no resumable
        // session URL, and no per-chunk offset write primitive: the
        // contract is a single atomic commit per request.
        //
        // The Release Links endpoint
        // (`POST /projects/{id}/releases/{tag}/assets/links`) does not
        // upload the asset bytes itself - it only registers an
        // arbitrary external URL as a release asset. Actual binary
        // hosting happens via Generic Packages
        // (`PUT /projects/{id}/packages/generic/{pkg}/{ver}/{file}`),
        // which is also single-shot streaming PUT without per-part
        // semantics.
        //
        // A fake-multipart wrapper would either buffer the whole
        // Base64-encoded blob (defeats streaming, doubles RAM) or
        // serialise per-chunk PUTs against the same JSON body
        // (impossible: contents API is non-resumable). We leave
        // `supports_multipart=false` and let the runner pick the legacy
        // single-stream path.
        super::TransferOptimizationHints::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = GitLabProvider::new(GitLabConfig {
            token: "t".to_string(),
            api_base: "https://gitlab.com/api/v4".to_string(),
            project_path: "group/project".to_string(),
            branch: "main".to_string(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        provider.current_path = "opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::GitLab,
            "opened",
            |path| provider.resolve_path(path),
        );
    }

    /// The branch the listing reads is part of the sync namespace: a profile
    /// switched to another branch, or a project whose default branch moved,
    /// is another tree of the same project and account. No identity before
    /// connect (the default branch is not known yet).
    #[test]
    fn the_sync_namespace_follows_the_branch_read() {
        let provider = |branch: &str, default_branch: &str, connected: bool| {
            let mut provider = GitLabProvider::new(GitLabConfig {
                token: "t".into(),
                api_base: "https://gitlab.example/api/v4".into(),
                project_path: "group/project".into(),
                branch: branch.into(),
                initial_path: None,
                accept_invalid_certs: false,
            })
            .unwrap();
            provider.account_email = Some("alice@gitlab".into());
            provider.account_id = Some(7);
            provider.project_id = Some(42);
            provider.default_branch = default_branch.into();
            provider.connected = connected;
            provider.sync_namespace_identity()
        };
        assert!(provider("main", "main", false).is_none());
        let main = provider("main", "main", true).unwrap();
        assert_eq!(provider("main", "develop", true).unwrap(), main);
        assert_ne!(provider("develop", "main", true).unwrap(), main);
        assert_eq!(provider("", "main", true).unwrap(), main);
        assert_ne!(provider("", "develop", true).unwrap(), main);
    }

    #[test]
    fn gitlab_project_token_identity_is_stable_by_project_and_branch() {
        let identity = |branch: &str| {
            let mut provider = GitLabProvider::new(GitLabConfig {
                token: "t".into(),
                api_base: "https://gitlab.example/api/v4".into(),
                project_path: "group/project".into(),
                branch: branch.into(),
                initial_path: None,
                accept_invalid_certs: false,
            })
            .unwrap();
            provider.project_id = Some(42);
            provider.connected = true;
            provider.sync_namespace_identity().unwrap()
        };
        assert_eq!(identity("main"), identity("main"));
        assert_ne!(identity("main"), identity("develop"));
    }

    #[test]
    fn gitlab_user_model_deserializes_stable_id() {
        let user: GitLabUser = serde_json::from_value(serde_json::json!({
            "id": 123,
            "username": "alice",
            "email": "alice@example.test",
            "name": "Alice"
        }))
        .unwrap();
        assert_eq!(user.id, Some(123));
    }

    async fn connect_with_gitlab_user(
        user_status: u16,
        user: serde_json::Value,
        project_status: u16,
    ) -> (
        GitLabProvider,
        Result<(), ProviderError>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let user = user.clone();
            async move {
                if uri.path().ends_with("/user") {
                    return (
                        axum::http::StatusCode::from_u16(user_status).unwrap(),
                        axum::Json(user),
                    )
                        .into_response();
                }
                if uri.path().ends_with("/projects/group%2Fproject") {
                    return (
                        axum::http::StatusCode::from_u16(project_status).unwrap(),
                        axum::Json(serde_json::json!({
                            "id": 42,
                            "name": "project",
                            "path_with_namespace": "group/project",
                            "default_branch": "main",
                            "visibility": "private",
                            "repository_size": 0
                        })),
                    )
                        .into_response();
                }
                if uri.path().ends_with("/repository/branches/main") {
                    return axum::Json(serde_json::json!({
                        "name": "main",
                        "protected": false,
                        "default": true,
                        "can_push": false
                    }))
                    .into_response();
                }
                (
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({"message": "Not Found"})),
                )
                    .into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitLabProvider::new(GitLabConfig {
            token: "t".into(),
            api_base,
            project_path: "group/project".into(),
            branch: "main".into(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        let outcome = provider.connect().await;
        (provider, outcome, server)
    }

    #[tokio::test]
    async fn gitlab_connect_requires_user_id_except_for_project_tokens() {
        let user = || {
            serde_json::json!({
                "id": 7,
                "username": "alice",
                "email": "shared@example.test",
                "name": "Alice"
            })
        };
        let (provider, outcome, server) = connect_with_gitlab_user(200, user(), 200).await;
        outcome.unwrap();
        assert_eq!(
            provider.sync_namespace_identity(),
            Some(serde_json::json!(["gitlab", 7, 42, "main"]).to_string())
        );
        assert_eq!(
            provider.durable_account_identity().as_deref(),
            Some(serde_json::json!(["gitlab", 7]).to_string().as_str())
        );
        assert_eq!(
            provider.endpoint_identity().account,
            serde_json::json!(["gitlab", 7]).to_string()
        );
        server.abort();

        let (provider, outcome, server) = connect_with_gitlab_user(401, user(), 200).await;
        outcome.unwrap();
        let project_token_identity = provider.sync_namespace_identity().unwrap();
        assert_eq!(
            project_token_identity,
            serde_json::json!(["gitlab", "project-token", 42, "main"]).to_string()
        );
        assert!(provider.durable_account_identity().is_none());
        assert!(provider.endpoint_identity().account.is_empty());
        server.abort();

        let (other, outcome, server) = connect_with_gitlab_user(401, user(), 200).await;
        outcome.unwrap();
        assert_eq!(
            project_token_identity,
            other.sync_namespace_identity().unwrap()
        );
        assert!(other.durable_account_identity().is_none());
        server.abort();

        let (provider, outcome, server) = connect_with_gitlab_user(
            200,
            serde_json::json!({"username": "alice", "email": "shared@example.test"}),
            200,
        )
        .await;
        assert!(matches!(outcome, Err(ProviderError::ParseError(_))));
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.account_email().is_none());
        server.abort();

        let (provider, outcome, server) = connect_with_gitlab_user(200, user(), 500).await;
        assert!(outcome.is_err());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.account_email().is_none());
        assert!(provider.endpoint_identity().account.is_empty());
        server.abort();
    }

    #[test]
    fn gitlab_endpoint_identity_distinguishes_instances() {
        let provider = |api_base: &str| {
            let mut provider = GitLabProvider::new(GitLabConfig {
                token: "t".into(),
                api_base: api_base.into(),
                project_path: "group/project".into(),
                branch: "main".into(),
                initial_path: None,
                accept_invalid_certs: false,
            })
            .unwrap();
            provider.account_id = Some(7);
            provider.project_id = Some(42);
            provider.connected = true;
            provider.endpoint_identity()
        };
        let first = provider("https://one.example/api/v4");
        let second = provider("https://two.example/api/v4");
        assert_ne!(first, second);
        assert_eq!(first.host, "https://one.example/api/v4");
        assert_eq!(second.host, "https://two.example/api/v4");
    }

    #[tokio::test]
    async fn gitlab_sync_identity_uses_stable_user_and_project_ids_not_email() {
        let mut provider = GitLabProvider::new(GitLabConfig {
            token: "t".into(),
            api_base: "https://gitlab.example/api/v4".into(),
            project_path: "group/project".into(),
            branch: "main".into(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        assert!(provider.sync_namespace_identity().is_none());
        provider.account_email = Some("shared@example.test".into());
        provider.account_id = Some(7);
        provider.project_id = Some(42);
        provider.connected = true;
        let initial = provider.sync_namespace_identity().unwrap();
        assert!(!initial.contains("shared@example.test"));
        let budget = provider.endpoint_identity().account;
        provider.branch = "develop".into();
        assert_ne!(provider.sync_namespace_identity().unwrap(), initial);
        assert_eq!(provider.endpoint_identity().account, budget);
        provider.branch = "main".into();

        provider.account_email = Some("renamed@example.test".into());
        assert_eq!(provider.sync_namespace_identity().unwrap(), initial);
        provider.account_id = Some(8);
        assert_ne!(provider.sync_namespace_identity().unwrap(), initial);

        provider.account_id = None;
        provider.project_id = Some(42);
        let project_token = provider.sync_namespace_identity().unwrap();
        assert!(!project_token.contains("renamed@example.test"));
        provider.account_email = None;
        assert_eq!(provider.sync_namespace_identity().unwrap(), project_token);

        provider.disconnect().await.unwrap();
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.account_id.is_none());
        assert!(provider.project_id.is_none());
    }

    #[tokio::test]
    async fn probe_contract_gitlab_file_404_does_not_hide_a_directory() {
        use axum::response::IntoResponse;
        let app = axum::Router::new().fallback(axum::routing::get(|uri: axum::http::Uri| async move {
            if uri.path().ends_with("/denied") {
                (axum::http::StatusCode::FORBIDDEN, "denied").into_response()
            } else if uri.path().ends_with("/file") {
                axum::Json(serde_json::json!({"file_name":"file","file_path":"file","size":3,"encoding":"base64","blob_id":"b","commit_id":"c","last_commit_id":"c"})).into_response()
            } else if uri.path().ends_with("/repository/tree") {
                if uri.query().unwrap_or("").contains("path=sub") {
                    axum::Json(serde_json::json!([])).into_response()
                } else {
                    axum::Json(serde_json::json!([{"id":"folder","name":"dir","type":"tree","path":"dir","mode":"040000"}])).into_response()
                }
            } else { (axum::http::StatusCode::NOT_FOUND, axum::Json(serde_json::json!({"message":"404 File Not Found"}))).into_response() }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = GitLabProvider::new(GitLabConfig {
            token: "t".into(),
            api_base: format!("http://{addr}/api/v4"),
            project_path: "o/r".into(),
            branch: "main".into(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        provider.connected = true;
        assert!(provider.stat("/dir").await.unwrap().is_dir);
        assert!(provider.stat("/").await.unwrap().is_dir);
        assert!(!provider.stat("/file").await.unwrap().is_dir);
        assert!(!provider.exists("/missing").await.unwrap());
        assert!(provider.exists("/denied").await.is_err());
        // An absolute path ignores the session's working folder.
        provider.current_path = "sub".into();
        assert!(provider.stat("/dir").await.unwrap().is_dir);
        assert!(provider.exists("/dir").await.unwrap());
        server.abort();
    }

    /// A download that fills the disk, of a repository file or of a release
    /// asset, leaves the file it was to replace whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_download_that_fills_the_disk_keeps_the_file_there() {
        use super::super::atomic_write::full_disk;
        full_disk::run(
            module_path!(),
            "a_download_that_fills_the_disk_keeps_the_file_there",
            async {
                let app = axum::Router::new()
                    .fallback(axum::routing::get(|| async { "g".repeat(full_disk::BODY) }));
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let api_base = format!("http://{addr}/api/v4");
                let mut provider = GitLabProvider::new(GitLabConfig {
                    token: "t".into(),
                    api_base: api_base.clone(),
                    project_path: "o/r".into(),
                    branch: "main".into(),
                    initial_path: None,
                    accept_invalid_certs: false,
                })
                .unwrap();
                provider.connected = true;
                full_disk::keeps_the_file_there(&mut provider, "/a.txt").await;

                let dir = tempfile::tempdir().unwrap();
                let asset = dir.path().join("asset.zip");
                std::fs::write(&asset, b"the user's file").unwrap();
                let outcome = provider
                    .download_release_asset(&format!("{api_base}/asset"), asset.to_str().unwrap())
                    .await;
                assert!(outcome.is_err(), "the disk is full");
                assert_eq!(std::fs::read(&asset).unwrap(), b"the user's file");
            },
        );
    }

    /// A rename is a commit with a `move` action: onto its own path it sent
    /// a commit that moves the file onto the path it already has, which
    /// GitLab refuses like any move onto an existing path. It is a no-op
    /// everywhere else: no request is sent.
    #[tokio::test]
    async fn a_rename_onto_its_own_path_sends_no_commit() {
        use std::sync::{Arc, Mutex};
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&requests);
        let app = axum::Router::new().fallback(axum::routing::any(move |uri: axum::http::Uri| {
            seen.lock().unwrap().push(uri.path().to_string());
            async { "{}" }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = GitLabProvider::new(GitLabConfig {
            token: "t".to_string(),
            api_base: format!("http://{addr}/api/v4"),
            project_path: "group/project".to_string(),
            branch: "main".to_string(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        provider.connected = true;
        provider.rename("/a.txt", "/a.txt").await.expect("a no-op");
        {
            let seen_requests = requests.lock().unwrap().clone();
            assert!(seen_requests.is_empty(), "{:?}", seen_requests);
        }
    }

    /// A recursive delete is one commit deleting every blob the recursive
    /// tree of the folder lists. A tree of `docs` that also listed
    /// `other/keep.txt` had that file deleted in the commit. The delete
    /// fails before it commits anything.
    #[tokio::test]
    async fn a_recursive_delete_never_commits_a_path_outside_the_folder() {
        use std::sync::{Arc, Mutex};
        let commits: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&commits);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let path = req.uri().path().to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 16)
                        .await
                        .unwrap();
                    let reply = if path.ends_with("/repository/tree") {
                        serde_json::json!([
                            { "id": "1", "name": "a.txt", "type": "blob", "path": "docs/a.txt", "mode": "100644" },
                            { "id": "2", "name": "keep.txt", "type": "blob", "path": "other/keep.txt", "mode": "100644" },
                        ])
                    } else {
                        seen.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).to_string());
                        serde_json::json!({ "id": "c" })
                    };
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(reply.to_string()))
                        .unwrap()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = GitLabProvider::new(GitLabConfig {
            token: "t".to_string(),
            api_base: format!("http://{addr}/api/v4"),
            project_path: "group/project".to_string(),
            branch: "main".to_string(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        provider.connected = true;
        let outcome = provider.rmdir_recursive("/docs").await;
        let commits = commits.lock().unwrap().clone();
        assert!(outcome.is_err(), "{commits:?}");
        assert!(commits.is_empty(), "{commits:?}");
    }

    /// A commit that moves a file onto an existing path is refused, so there
    /// is no one-step replace. The answer is no, so the callers that need one
    /// (CLI `edit`, MCP `remote_edit`, the crypt marker paths) refuse before
    /// they write.
    #[tokio::test]
    async fn gitlab_does_not_claim_an_atomic_replace() {
        let mut p = GitLabProvider::new(GitLabConfig {
            token: "t".to_string(),
            api_base: "http://127.0.0.1/api/v4".to_string(),
            project_path: "group/project".to_string(),
            branch: "main".to_string(),
            initial_path: None,
            accept_invalid_certs: false,
        })
        .unwrap();
        assert!(!p.supports_atomic_replace().await.unwrap());
        assert!(!p.replace_sets_aside());
    }

    #[test]
    fn parse_host_field_accepts_owner_repo_shorthand() {
        let (api, path) = parse_host_field("owner/repo").unwrap();
        assert_eq!(api, "https://gitlab.com/api/v4");
        assert_eq!(path, "owner/repo");
    }

    #[test]
    fn parse_host_field_accepts_self_hosted_instance_url() {
        let (api, path) = parse_host_field("https://gitlab.example.com/group/project").unwrap();
        assert_eq!(api, "https://gitlab.example.com/api/v4");
        assert_eq!(path, "group/project");
    }

    #[test]
    fn parse_host_field_strips_scheme_and_upgrades_to_https() {
        // The helper accepts both http:// and https:// prefixes but the
        // computed api_base is always https://: input scheme is dropped as a
        // defense-in-depth measure. Test asserts the actual behavior so any
        // future change is intentional.
        let (api, path) = parse_host_field("http://gitlab.local/team/svc/").unwrap();
        assert_eq!(api, "https://gitlab.local/api/v4");
        assert_eq!(path, "team/svc");

        // https input works identically
        let (api2, _) = parse_host_field("https://gitlab.local/team/svc").unwrap();
        assert_eq!(api2, "https://gitlab.local/api/v4");
    }

    #[test]
    fn parse_host_field_handles_nested_groups() {
        let (api, path) = parse_host_field("https://gitlab.com/team/sub/project").unwrap();
        assert_eq!(api, "https://gitlab.com/api/v4");
        assert_eq!(path, "team/sub/project");
    }

    #[test]
    fn parse_host_field_rejects_missing_project_path() {
        // Only a domain, no project segment
        assert!(parse_host_field("gitlab.com").is_err());
        assert!(parse_host_field("gitlab.com/").is_err());
        // Empty input
        assert!(parse_host_field("").is_err());
    }

    /// A self-hosted instance named by a short name with its port, by
    /// localhost or by an IP address is that instance, port kept: on 4.2.7
    /// these sent the token to gitlab.com. A bare name stays a project owner
    /// on gitlab.com, and a segment that names an instance but is not a valid
    /// address is refused, never read as an owner. The table is shared with
    /// `gitlabInstanceOf` in the connection form, so the two rules cannot
    /// drift apart.
    #[test]
    fn a_self_hosted_host_field_names_its_instance_never_gitlab_com() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../src/shared/gitlab-instance-cases.json"
        ))
        .expect("the shared table parses");
        let cases = table["cases"].as_array().expect("cases");
        assert!(cases.iter().any(|case| case["instance"].is_null()));
        for case in cases {
            let server = case["server"].as_str().unwrap();
            match case["instance"].as_str() {
                Some(instance) => assert_eq!(
                    parse_host_field(server).unwrap(),
                    (
                        format!("https://{instance}/api/v4"),
                        case["project"].as_str().unwrap().to_string()
                    ),
                    "{server}"
                ),
                None => assert!(parse_host_field(server).is_err(), "{server}"),
            }
        }
    }

    /// A refused authority can hold credentials (`user:password@host`), and a
    /// secret must never reach an error message: the refusal is a fixed
    /// string, so the password is in neither the message nor its Display.
    #[test]
    fn a_refused_host_never_leaks_credentials_into_the_error() {
        let err = parse_host_field("https://user:secret-pw@git.example.com/group/project")
            .expect_err("userinfo is refused");
        match err {
            ProviderError::InvalidConfig(msg) => {
                assert!(!msg.contains("secret-pw"), "{msg}");
                assert!(!msg.contains("user:"), "{msg}");
                assert!(!msg.to_string().contains("secret-pw"));
            }
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }

    /// The proof that nothing reaches gitlab.com: a connect to a saved
    /// profile naming a local instance by IP, by localhost or by IPv6 dials
    /// that listener. The connect is stopped at the first accept, so the
    /// client's retry budget (the TLS handshake fails on the listener) never
    /// runs and the test takes milliseconds.
    #[tokio::test]
    async fn a_self_hosted_instance_named_by_ip_or_localhost_is_dialed_itself() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let mut cases = vec![("127.0.0.1:0", "127.0.0.1"), ("127.0.0.1:0", "localhost")];
        if tokio::net::TcpListener::bind("[::1]:0").await.is_ok() {
            cases.push(("[::1]:0", "[::1]"));
        }
        for (bind, name) in cases {
            let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepted = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&accepted);
            let server = tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    seen.fetch_add(1, Ordering::SeqCst);
                    drop(socket);
                }
            });
            let config = ProviderConfig {
                name: "GitLab".into(),
                provider_type: crate::providers::ProviderType::GitLab,
                host: format!("{name}:{port}/group/project"),
                port: None,
                username: None,
                password: Some("glpat-test".into()),
                initial_path: Some("/".into()),
                extra: Default::default(),
            };
            let config = GitLabConfig::from_provider_config(&config).unwrap();
            assert_eq!(config.api_base, format!("https://{name}:{port}/api/v4"));
            let mut provider = GitLabProvider::new(config).unwrap();
            let connect = tokio::spawn(async move { provider.connect().await });
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            while accepted.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            connect.abort();
            assert!(accepted.load(Ordering::SeqCst) > 0, "{name}: no dial");
            server.abort();
        }
    }

    #[test]
    fn encode_project_path_percent_encodes_slashes_only() {
        assert_eq!(encode_project_path("group/project"), "group%2Fproject");
        assert_eq!(
            encode_project_path("team/sub/project"),
            "team%2Fsub%2Fproject"
        );
        // No slash → unchanged
        assert_eq!(encode_project_path("solo"), "solo");
        // Other characters stay as-is (they go through urlencode elsewhere)
        assert_eq!(encode_project_path("team-1/svc.api"), "team-1%2Fsvc.api");
    }

    #[test]
    fn encode_file_path_percent_encodes_slashes() {
        assert_eq!(encode_file_path("src/main.rs"), "src%2Fmain.rs");
        assert_eq!(encode_file_path("a/b/c"), "a%2Fb%2Fc");
        assert_eq!(encode_file_path("Cargo.toml"), "Cargo.toml");
    }

    #[test]
    fn absolute_paths_resolve_from_repository_root() {
        let provider = GitLabProvider::new(GitLabConfig {
            token: "t".to_string(),
            api_base: "https://gitlab.com/api/v4".to_string(),
            project_path: "group/project".to_string(),
            branch: "main".to_string(),
            initial_path: Some("nested/current".to_string()),
            accept_invalid_certs: false,
        })
        .unwrap();
        for (input, expected) in [
            ("/", ""),
            ("//", ""),
            ("/./", ""),
            ("/other/file.txt", "other/file.txt"),
            ("other/file.txt", "nested/current/other/file.txt"),
            ("", "nested/current"),
            (".", "nested/current"),
        ] {
            assert_eq!(provider.resolve_path(input), expected, "{input:?}");
        }
    }

    #[test]
    fn normalise_path_strips_slashes_and_dot() {
        assert_eq!(normalise_path(""), "");
        assert_eq!(normalise_path("/"), "");
        assert_eq!(normalise_path("."), "");
        assert_eq!(normalise_path("/src/main.rs/"), "src/main.rs");
        assert_eq!(normalise_path("///a///"), "a");
        assert_eq!(normalise_path("src/main.rs"), "src/main.rs");
    }
}
