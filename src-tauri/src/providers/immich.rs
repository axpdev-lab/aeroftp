//! Immich Storage Provider
//!
//! Implements StorageProvider for Immich photo management servers.
//! Uses API key authentication (x-api-key header).
//! Albums are shown as directories, media assets as files.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Deserialize;
use std::collections::HashMap;
use tracing::info;

use super::{
    sanitize_api_error, ProviderConfig, ProviderError, ProviderType, RemoteEntry,
    ShareLinkCapabilities, ShareLinkOptions, ShareLinkResult, StorageProvider, AEROFTP_USER_AGENT,
};

const IMMICH_DEVICE_ID: &str = "aeroftp-desktop";

/// Virtual folder names rendered at the root level alongside real albums.
const VIRTUAL_ALL_ASSETS: &str = "[All Assets]";
const VIRTUAL_FAVORITES: &str = "[Favorites]";

// ---------------------------------------------------------------------------
// API response structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImmichAlbum {
    id: String,
    album_name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    asset_count: u32,
    updated_at: Option<String>,
    #[allow(dead_code)]
    owner: Option<ImmichUser>,
}

/// Page size asked of `/search/metadata`. The walk follows `nextPage`, so this
/// is how many assets arrive per request, not a ceiling on the listing.
const SEARCH_PAGE_SIZE: u32 = 1000;

/// Refuse rather than walk for ever if a server never stops pointing forward.
/// At `SEARCH_PAGE_SIZE` this is five million assets, past any real library.
const SEARCH_MAX_PAGES: u32 = 5000;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImmichAsset {
    id: String,
    #[serde(default)]
    original_file_name: Option<String>,
    #[serde(default)]
    original_mime_type: Option<String>,
    #[serde(rename = "type")]
    asset_type: Option<String>, // IMAGE, VIDEO, AUDIO, OTHER
    file_created_at: Option<String>,
    file_modified_at: Option<String>,
    #[serde(default)]
    is_favorite: bool,
    #[serde(default)]
    is_trashed: bool,
    #[serde(default)]
    exif_info: Option<ImmichExif>,
    #[serde(default)]
    checksum: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct ImmichExif {
    #[serde(alias = "fileSizeInByte")]
    file_size: Option<u64>,
    #[serde(default)]
    make: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    image_width: Option<u32>,
    #[serde(default)]
    image_height: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct ImmichUser {
    id: Option<String>,
    email: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImmichServerPing {
    #[serde(default)]
    res: Option<String>, // "pong"
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImmichServerVersion {
    major: u32,
    minor: u32,
    patch: u32,
}

/// No `Debug`: it holds the key that opens the link, and its password.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImmichSharedLink {
    id: Option<String>,
    key: Option<String>,
    password: Option<String>,
    expires_at: Option<String>,
    allow_upload: Option<bool>,
    created_at: Option<String>,
    /// What the link opens: an album, or the assets it names.
    album: Option<ImmichLinked>,
    #[serde(default)]
    assets: Vec<ImmichLinked>,
}

#[derive(Deserialize)]
struct ImmichLinked {
    id: String,
}

impl ImmichSharedLink {
    fn stated(&self) -> super::StatedShareLink {
        super::StatedShareLink {
            edit: self.allow_upload,
            password: self.password.as_ref().is_some_and(|pw| !pw.is_empty()),
            expires_at: self
                .expires_at
                .as_ref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.to_utc()),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchMetadataResponse {
    assets: SearchMetadataAssets,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchMetadataAssets {
    #[serde(default)]
    items: Vec<ImmichAsset>,
    /// Page to ask for next, `null` on the last page. Immich 3.2.2 still
    /// answers with it (measured), and `nextCursor` beside it is null there.
    #[serde(default)]
    next_page: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImmichUploadResponse {
    id: String,
    status: Option<String>, // "created" or "duplicate"
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImmichCreateAlbumResponse {
    id: String,
    #[allow(dead_code)]
    album_name: Option<String>,
}

// ---------------------------------------------------------------------------
// Config & Provider structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ImmichConfig {
    pub base_url: String, // e.g. https://photos.example.com
    pub api_key: String,
}

impl ImmichConfig {
    pub fn new(base_url: &str, api_key: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
        }
    }

    pub fn from_provider_config(config: &ProviderConfig) -> Result<Self, ProviderError> {
        let host = config.host.trim();
        if host.is_empty() {
            return Err(ProviderError::Other(
                "Missing Immich server URL".to_string(),
            ));
        }
        // Parse instead of testing a prefix: `starts_with("http")` took
        // `httpd.example.com` for a URL and prefixed `HTTPS://host` or
        // `ftp://host` with a second scheme, which reqwest reads as a request
        // to a host named `https` or `ftp`.
        let base_url = match url::Url::parse(host) {
            Ok(u) if matches!(u.scheme(), "http" | "https") && u.has_host() => {
                u.as_str().to_string()
            }
            Ok(u) if host.contains("://") => {
                return Err(ProviderError::Other(format!(
                    "Unsupported Immich URL scheme '{}': use http:// or https://",
                    u.scheme()
                )));
            }
            // An explicit scheme that does not parse is a typo in a URL, not a
            // bare host: prefixing it would produce `https://http://...`.
            Err(e) if host.contains("://") => {
                return Err(ProviderError::Other(format!(
                    "Invalid Immich server URL '{host}': {e}"
                )));
            }
            _ => format!("https://{}", host),
        };

        let api_key = config
            .password
            .clone()
            .ok_or_else(|| ProviderError::Other("Missing API key".to_string()))?;

        Ok(Self::new(&base_url, &api_key))
    }
}

pub struct ImmichProvider {
    config: ImmichConfig,
    client: reqwest::Client,
    connected: bool,
    current_path: String,
    /// Album name -> album ID cache
    album_cache: HashMap<String, String>,
    /// Reverse album cache: album ID -> album name
    album_id_to_name: HashMap<String, String>,
    account_email: Option<String>,
    account_id: Option<String>,
    server_version: Option<String>,
}

impl ImmichProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: ImmichConfig) -> Self {
        let mut headers = HeaderMap::new();
        if let Ok(val) = HeaderValue::from_str(&config.api_key) {
            headers.insert("x-api-key", val);
        }

        // `x-api-key` is not a header reqwest strips on a cross-origin
        // redirect: keep redirects on the configured server.
        let client = reqwest::Client::builder()
            .user_agent(AEROFTP_USER_AGENT)
            .default_headers(headers)
            .redirect(super::redirect_policy::same_origin_redirect_policy())
            .connect_timeout(crate::providers::http_limits::limit(
                std::time::Duration::from_secs(15),
            ))
            .connect_timeout(crate::providers::http_limits::limit(
                std::time::Duration::from_secs(30),
            ))
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ))
            .build()
            .unwrap_or_default();

        Self {
            config,
            client,
            connected: false,
            current_path: "/".to_string(),
            album_cache: HashMap::new(),
            album_id_to_name: HashMap::new(),
            account_email: None,
            account_id: None,
            server_version: None,
        }
    }

    /// Build full API URL from a relative path.
    fn api_url(&self, path: &str) -> String {
        format!("{}/api{}", self.config.base_url, path)
    }

    /// Map an HTTP status code + body to a ProviderError.
    fn map_api_error(status: reqwest::StatusCode, body: &str, context: &str) -> ProviderError {
        let sanitized = sanitize_api_error(body);
        match status.as_u16() {
            401 => ProviderError::AuthenticationFailed(format!("{}: {}", context, sanitized)),
            403 => ProviderError::PermissionDenied(format!("{}: {}", context, sanitized)),
            404 => ProviderError::NotFound(format!("{}: {}", context, sanitized)),
            429 => ProviderError::Other(format!("Rate limited - {}: {}", context, sanitized)),
            500..=599 => {
                ProviderError::ConnectionFailed(format!("Server error {}: {}", status, sanitized))
            }
            _ => ProviderError::Other(format!("{} (HTTP {}): {}", context, status, sanitized)),
        }
    }

    // -----------------------------------------------------------------------
    // API helpers
    // -----------------------------------------------------------------------

    /// Remove a shared link (DELETE /api/shared-links/{id}).
    async fn delete_shared_link(&self, id: Option<&str>) -> Result<(), ProviderError> {
        // The id becomes a URL path segment.
        let id = id
            .filter(|id| super::is_link_id(id))
            .ok_or_else(|| ProviderError::NotFound("no shared link id".to_string()))?;
        let response = self
            .client
            .delete(self.api_url(&format!("/shared-links/{id}")))
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        Err(Self::map_api_error(status, &text, "Remove share link"))
    }

    /// List all albums (GET /api/albums).
    async fn list_albums(&self) -> Result<Vec<ImmichAlbum>, ProviderError> {
        let url = self.api_url("/albums");
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "List albums"));
        }

        response
            .json::<Vec<ImmichAlbum>>()
            .await
            .map_http_err(|e| ProviderError::ParseError(format!("Parse albums: {}", e)))
    }

    /// Every asset inside an album.
    ///
    /// Asked through `POST /search/metadata` with `albumIds`, not through
    /// `GET /albums/{id}`. That endpoint carried an `assets` array until
    /// Immich 3.0.0 and does not any more: measured against 3.2.2, its answer
    /// has `assetCount` and no `assets` key at all, so reading the field gave
    /// an empty album while the same response said the album was not empty,
    /// and `#[serde(default)]` meant nothing ever errored. `albumIds` is
    /// accepted from 2.7.5 through 3.2.2, so one path serves both.
    async fn get_album_assets(&self, album_id: &str) -> Result<Vec<ImmichAsset>, ProviderError> {
        self.search_metadata_paged(None, None, Some(album_id), SEARCH_PAGE_SIZE)
            .await
    }

    /// Resolve album title to ID, using cache or refreshing from API.
    async fn resolve_album_id(&mut self, title: &str) -> Result<String, ProviderError> {
        if let Some(id) = self.album_cache.get(title) {
            return Ok(id.clone());
        }

        // Refresh cache from API
        let albums = self.list_albums().await?;
        for album in &albums {
            self.album_cache
                .insert(album.album_name.clone(), album.id.clone());
            self.album_id_to_name
                .insert(album.id.clone(), album.album_name.clone());
        }

        self.album_cache
            .get(title)
            .cloned()
            .ok_or_else(|| ProviderError::NotFound(title.to_string()))
    }

    /// Find an asset by filename inside an album or virtual folder.
    async fn resolve_asset(&mut self, path: &str) -> Result<(String, ImmichAsset), ProviderError> {
        let (folder, filename) = Self::parse_path(path);
        let folder_name = folder.ok_or_else(|| {
            ProviderError::InvalidPath("Path must include an album/folder".to_string())
        })?;
        let filename = filename.ok_or_else(|| {
            ProviderError::InvalidPath("Path must include a filename".to_string())
        })?;

        let (album_id, items) = match folder_name {
            VIRTUAL_ALL_ASSETS => {
                let items = self.search_metadata(None, None, SEARCH_PAGE_SIZE).await?;
                (String::new(), items)
            }
            VIRTUAL_FAVORITES => {
                let items = self
                    .search_metadata(None, Some(true), SEARCH_PAGE_SIZE)
                    .await?;
                (String::new(), items)
            }
            album_title => {
                let album_id = self.resolve_album_id(album_title).await?;
                let items = self.get_album_assets(&album_id).await?;
                (album_id, items)
            }
        };

        // Only within the folder that was asked for. There used to be a
        // fallback here that searched the whole library by filename, and its
        // own comment gave the reason: album responses came back with a
        // truncated or empty embedded `assets` list, so a file that was really
        // there could not be found. That cause is gone, because album contents
        // now come from `search_metadata` with `albumIds` and are read to the
        // last page. What the fallback left behind is a hazard: it dropped both
        // the album and the favourite filter, so a file of the same name
        // somewhere else in the library answered for this one, and `download`,
        // `download_to_bytes` and `delete` all act on the id it returned. A
        // name that is not in this folder is absent from this folder.
        let mut named = items
            .into_iter()
            .filter(|a| !a.is_trashed && a.original_file_name.as_deref() == Some(filename));
        let asset = named
            .next()
            .ok_or_else(|| ProviderError::NotFound(format!("{}/{}", folder_name, filename)))?;
        // Immich keeps photos by id and allows two of the same name: taking the
        // first would open, share or delete one the caller may not mean.
        if named.next().is_some() {
            return Err(ProviderError::Other(format!(
                "{folder_name} holds more than one photo named {filename}: \
                 rename or remove one of them in Immich first"
            )));
        }

        Ok((album_id, asset))
    }

    /// Search assets via POST /api/search/metadata.
    async fn search_metadata(
        &self,
        original_filename: Option<&str>,
        is_favorite: Option<bool>,
        size: u32,
    ) -> Result<Vec<ImmichAsset>, ProviderError> {
        self.search_metadata_paged(original_filename, is_favorite, None, size)
            .await
    }

    /// Every asset of a `POST /search/metadata`, with its size where known.
    ///
    /// Immich gives the size only with `withExif`, and then leaves out every
    /// asset whose metadata it has not read yet (seen on 4.0.1). A photo
    /// missing from a listing is one `sync --delete` would remove, so the list
    /// comes from a walk without it and the second walk only adds the sizes.
    async fn search_metadata_paged(
        &self,
        original_filename: Option<&str>,
        is_favorite: Option<bool>,
        album_id: Option<&str>,
        size: u32,
    ) -> Result<Vec<ImmichAsset>, ProviderError> {
        let (mut all, sized) = tokio::try_join!(
            self.walk_metadata(original_filename, is_favorite, album_id, size, false),
            self.walk_metadata(original_filename, is_favorite, album_id, size, true),
        )?;
        let mut exif: HashMap<String, ImmichExif> = sized
            .into_iter()
            .filter_map(|a| a.exif_info.map(|e| (a.id, e)))
            .collect();
        // A photo added while the pages are read moves the others down: the last
        // of one page comes back as the first of the next.
        let mut listed = std::collections::HashSet::new();
        all.retain(|asset| listed.insert(asset.id.clone()));
        for asset in &mut all {
            if let Some(info) = exif.remove(&asset.id) {
                asset.exif_info = Some(info);
            }
        }
        Ok(all)
    }

    /// Walk `POST /search/metadata` to the end and return everything.
    ///
    /// The previous form sent `page: 1` and ignored `nextPage`, so any library
    /// or album past one page came back cut short with nothing to say it was:
    /// a partial list that looks whole is what makes `sync --delete` treat the
    /// files missing from it as orphans. A page that cannot be read is an
    /// error, never a shorter list.
    async fn walk_metadata(
        &self,
        original_filename: Option<&str>,
        is_favorite: Option<bool>,
        album_id: Option<&str>,
        size: u32,
        with_exif: bool,
    ) -> Result<Vec<ImmichAsset>, ProviderError> {
        let url = self.api_url("/search/metadata");
        let mut all: Vec<ImmichAsset> = Vec::new();
        let mut page: u64 = 1;
        let mut seen_pages: u32 = 0;

        loop {
            let mut body = serde_json::json!({
                "size": size,
                "page": page
            });
            if with_exif {
                body["withExif"] = serde_json::Value::Bool(true);
            }

            if let Some(fname) = original_filename {
                body["originalFileName"] = serde_json::Value::String(fname.to_string());
            }
            if let Some(fav) = is_favorite {
                body["isFavorite"] = serde_json::Value::Bool(fav);
            }
            if let Some(id) = album_id {
                body["albumIds"] =
                    serde_json::Value::Array(vec![serde_json::Value::String(id.to_string())]);
            }

            let response = self
                .client
                .post(&url)
                .header("Content-Type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !response.status().is_success() {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                return Err(Self::map_api_error(
                    status,
                    &text,
                    &format!("Search metadata (page {page})"),
                ));
            }

            let result: SearchMetadataResponse = response
                .json()
                .await
                .map_http_err(|e| ProviderError::ParseError(format!("Parse search: {}", e)))?;

            all.extend(result.assets.items);
            seen_pages += 1;

            let Some(next) = result.assets.next_page.filter(|n| !n.is_empty()) else {
                return Ok(all);
            };
            let next: u64 = next.parse().map_err(|_| {
                ProviderError::ParseError(format!(
                    "Search metadata: server asked for page {next:?}, which is not a page number"
                ))
            })?;
            // A server that points backwards or at itself would spin here for
            // ever and hand back duplicates; refuse instead of looping.
            if next <= page {
                return Err(ProviderError::Other(format!(
                    "Search metadata: page {page} pointed back to page {next}"
                )));
            }
            if seen_pages >= SEARCH_MAX_PAGES {
                return Err(ProviderError::Other(format!(
                    "Search metadata: stopped after {SEARCH_MAX_PAGES} pages with more to read; \
                     the listing would have been incomplete"
                )));
            }
            page = next;
        }
    }

    /// Convert an ImmichAsset into a RemoteEntry.
    fn asset_to_remote_entry(&self, asset: &ImmichAsset, path_prefix: &str) -> RemoteEntry {
        let filename = asset
            .original_file_name
            .clone()
            .unwrap_or_else(|| format!("asset_{}", asset.id));
        let size = asset
            .exif_info
            .as_ref()
            .and_then(|e| e.file_size)
            .unwrap_or(0);
        let modified = asset
            .file_modified_at
            .clone()
            .or_else(|| asset.file_created_at.clone());
        let mime = asset.original_mime_type.clone();

        let path = format!("{}/{}", path_prefix.trim_end_matches('/'), filename);

        let mut metadata = HashMap::new();
        metadata.insert("id".to_string(), asset.id.clone());
        if let Some(ref t) = asset.asset_type {
            metadata.insert("assetType".to_string(), t.clone());
        }
        if asset.is_favorite {
            metadata.insert("favorite".to_string(), "true".to_string());
        }
        if let Some(ref checksum) = asset.checksum {
            metadata.insert("checksum".to_string(), checksum.clone());
        }
        if let Some(ref exif) = asset.exif_info {
            if let Some(ref make) = exif.make {
                metadata.insert("cameraMake".to_string(), make.clone());
            }
            if let Some(ref model) = exif.model {
                metadata.insert("cameraModel".to_string(), model.clone());
            }
            if let Some(w) = exif.image_width {
                metadata.insert("width".to_string(), w.to_string());
            }
            if let Some(h) = exif.image_height {
                metadata.insert("height".to_string(), h.to_string());
            }
        }

        RemoteEntry {
            name: filename,
            path,
            is_dir: false,
            size,
            modified,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: mime,
            metadata,
        }
    }

    /// The path a listing of `path` reads: `.` is the folder that was opened.
    fn listed_path<'a>(&'a self, path: &'a str) -> &'a str {
        if path == "." || path.is_empty() {
            &self.current_path
        } else {
            path
        }
    }

    /// Parse a path to extract the top-level segment (album name or virtual
    /// folder) and the remaining filename, if any.
    ///
    /// Examples:
    ///   "/" -> (None, None)
    ///   "/Vacation" -> (Some("Vacation"), None)
    ///   "/Vacation/photo.jpg" -> (Some("Vacation"), Some("photo.jpg"))
    ///   "/[All Assets]/photo.jpg" -> (Some("[All Assets]"), Some("photo.jpg"))
    fn parse_path(path: &str) -> (Option<&str>, Option<&str>) {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return (None, None);
        }
        match trimmed.find('/') {
            Some(pos) => {
                let folder = &trimmed[..pos];
                let rest = &trimmed[pos + 1..];
                if rest.is_empty() {
                    (Some(folder), None)
                } else {
                    (Some(folder), Some(rest))
                }
            }
            None => (Some(trimmed), None),
        }
    }

    /// Generate a deviceAssetId from filename + file size using SHA-256.
    fn device_asset_id(filename: &str, file_size: u64) -> String {
        use sha2::{Digest, Sha256};
        let input = format!("{}{}", filename, file_size);
        let hash = Sha256::digest(input.as_bytes());
        format!("{:x}", hash)
    }
}

// ---------------------------------------------------------------------------
// StorageProvider trait implementation
// ---------------------------------------------------------------------------

impl ImmichProvider {
    /// Immich stores the same photo once: an upload of one it holds answers
    /// `duplicate` with the asset that is there. That is a success for an
    /// upload, or a sync would fail on every run. For a copy (`is_copy`) it is
    /// one only when the asset shows at the destination.
    async fn upload_asset(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        is_copy: bool,
    ) -> Result<(), ProviderError> {
        let file_meta = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Read error: {}", e)))?;
        let total_size = file_meta.len();

        // If remote_path is a directory (ends with / or is a virtual folder),
        // derive filename from the local file path.
        let (folder, parsed_filename) = Self::parse_path(remote_path);
        let filename = if let Some(f) = parsed_filename {
            f.to_string()
        } else {
            // No filename in remote path: derive from local path
            std::path::Path::new(local_path)
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .ok_or_else(|| {
                    ProviderError::InvalidPath("Upload path must include a filename".to_string())
                })?
        };

        // Determine target album.
        // Root or virtual folder → auto-create "Album-NN" album.
        // Filename-looking folder (has extension) in root → same auto-create.
        let album_id: Option<String> = match folder {
            None | Some(VIRTUAL_ALL_ASSETS) | Some(VIRTUAL_FAVORITES) => None,
            Some(name) if name.contains('.') && parsed_filename.is_none() => None,
            Some(album_title) => Some(self.resolve_album_id(album_title).await?),
        };

        // Read file bytes
        let content = tokio::fs::read(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Read error: {}", e)))?;

        // Guess MIME type from extension
        let mime_type = mime_guess::from_path(&filename)
            .first_or_octet_stream()
            .to_string();

        // Build timestamps from file metadata
        let now = chrono::Utc::now().to_rfc3339();
        let file_created_at = file_meta
            .created()
            .ok()
            .map(|t| {
                let dt: chrono::DateTime<chrono::Utc> = t.into();
                dt.to_rfc3339()
            })
            .unwrap_or_else(|| now.clone());
        let file_modified_at = file_meta
            .modified()
            .ok()
            .map(|t| {
                let dt: chrono::DateTime<chrono::Utc> = t.into();
                dt.to_rfc3339()
            })
            .unwrap_or_else(|| now.clone());

        // Generate deviceAssetId
        let device_asset_id = Self::device_asset_id(&filename, total_size);

        // Build multipart form
        let file_part = reqwest::multipart::Part::bytes(content)
            .file_name(filename.clone())
            .mime_str(&mime_type)
            .map_err(|e| ProviderError::Other(format!("MIME error: {}", e)))?;

        let form = reqwest::multipart::Form::new()
            .part("assetData", file_part)
            .text("deviceAssetId", device_asset_id)
            .text("deviceId", IMMICH_DEVICE_ID.to_string())
            .text("fileCreatedAt", file_created_at)
            .text("fileModifiedAt", file_modified_at);

        // POST /api/assets
        let upload_url = self.api_url("/assets");
        let response = self
            .client
            .post(&upload_url)
            .multipart(form)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            // Immich rejects non-media files (text, archives, office docs) with
            // a 400 whose sanitized body is often cryptic or just `{`. Detect
            // that shape and return a self-explanatory message so users and
            // AI agents know why the upload was refused.
            if status == reqwest::StatusCode::BAD_REQUEST {
                let lower = text.to_lowercase();
                // Kept as text (#1506 row 164): Immich's 400 for an unsupported asset type has no code.
                let mime_hint = lower.contains("unsupported")
                    || lower.contains("asset type")
                    || lower.contains("mime")
                    || lower.contains("not allowed");
                if mime_hint || text.trim().is_empty() || text.trim() == "{" {
                    return Err(ProviderError::NotSupported(
                        "Immich accepts only media files (JPG, PNG, HEIC, MP4, MOV). \
                         Non-media files (text, archive, office documents) are rejected."
                            .to_string(),
                    ));
                }
            }
            return Err(Self::map_api_error(status, &text, "Upload asset"));
        }

        let upload_result: ImmichUploadResponse = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(format!("Parse upload: {}", e)))?;

        if is_copy && upload_result.status.as_deref() == Some("duplicate") {
            self.check_a_copy_shows(&upload_result.id, folder, parsed_filename)
                .await?;
        }

        // If uploading to a specific album, add the asset to it
        if let Some(ref aid) = album_id {
            let add_url = self.api_url(&format!("/albums/{}/assets", aid));
            let add_body = serde_json::json!({
                "ids": [upload_result.id]
            });

            let add_resp = self
                .client
                .put(&add_url)
                .header("Content-Type", "application/json")
                .body(add_body.to_string())
                .send()
                .await
                .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

            if !add_resp.status().is_success() {
                let status = add_resp.status();
                let text = add_resp.text().await.unwrap_or_default();
                return Err(Self::map_api_error(status, &text, "Add asset to album"));
            }
            if is_copy {
                let results = add_resp
                    .json::<Vec<serde_json::Value>>()
                    .await
                    .map_http_err(|_| {
                        ProviderError::ParseError("Invalid Immich album result".into())
                    })?;
                // `duplicate` is Immich's word for a photo the album holds already.
                if !results.iter().any(|r| {
                    r["id"] == upload_result.id
                        && (r["success"] == true || r["error"] == "duplicate")
                }) {
                    return Err(ProviderError::TransferFailed(
                        "Immich did not confirm the photo in the destination album".into(),
                    ));
                }
            }
        }

        if let Some(ref cb) = on_progress {
            cb(total_size, total_size);
        }

        info!(
            "Uploaded {} to {} (asset_id={})",
            local_path, remote_path, upload_result.id
        );
        Ok(())
    }

    /// Whether `asset_id`, the photo Immich gave back for a copy to
    /// `folder`/`name`, shows there: an album takes it under the name it has,
    /// favorites hold only a favorite, and the root lists no photo. Called
    /// before the album is touched, so a refused copy changes nothing.
    async fn check_a_copy_shows(
        &self,
        asset_id: &str,
        folder: Option<&str>,
        name: Option<&str>,
    ) -> Result<(), ProviderError> {
        let response = self
            .client
            .get(self.api_url(&format!("/assets/{asset_id}")))
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Read copied asset"));
        }
        let asset: ImmichAsset = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(format!("Parse asset: {}", e)))?;
        let held = asset.original_file_name.as_deref();
        if name.is_some()
            && held == name
            && (folder != Some(VIRTUAL_FAVORITES) || asset.is_favorite)
        {
            return Ok(());
        }
        Err(ProviderError::NotSupported(format!(
            "Immich keeps one copy of each photo and already has this one as '{}'. It can be added to another album under that name, not copied: nothing was copied",
            held.unwrap_or(asset_id)
        )))
    }

    /// The API's delete of a folder, which takes whatever the folder holds
    /// along: `rmdir` reaches it only for a folder that listed empty,
    /// `rmdir_recursive` for any.
    async fn remove_folder_whole(&mut self, path: &str) -> Result<(), ProviderError> {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return Err(ProviderError::InvalidPath("Cannot delete root".to_string()));
        }

        if trimmed == VIRTUAL_ALL_ASSETS || trimmed == VIRTUAL_FAVORITES {
            return Err(ProviderError::InvalidPath(
                "Cannot delete virtual folders".to_string(),
            ));
        }

        let album_id = self.resolve_album_id(trimmed).await?;

        // DELETE /api/albums/{id} - deletes album but NOT its assets
        let url = self.api_url(&format!("/albums/{}", album_id));
        let response = self
            .client
            .delete(&url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Delete album"));
        }

        // Clean cache
        self.album_cache.remove(trimmed);
        self.album_id_to_name.remove(&album_id);

        info!("Deleted album '{}' (id={})", trimmed, album_id);
        Ok(())
    }
}

impl ImmichProvider {
    fn apply_user(&mut self, user: &ImmichUser) {
        self.account_id = user.id.clone();
        self.account_email = user.email.clone();
    }
}

#[async_trait]
impl StorageProvider for ImmichProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Immich
    }

    fn display_name(&self) -> String {
        format!("Immich ({})", self.config.base_url)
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
            .then(|| serde_json::json!(["immich", account_id]).to_string())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        self.account_email = None;
        // 1. Ping
        let ping_url = self.api_url("/server/ping");
        let ping_resp = self
            .client
            .get(&ping_url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !ping_resp.status().is_success() {
            let status = ping_resp.status();
            let text = ping_resp.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Server ping"));
        }

        let ping: ImmichServerPing = ping_resp
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(format!("Parse ping: {}", e)))?;

        if ping.res.as_deref() != Some("pong") {
            return Err(ProviderError::ConnectionFailed(
                "Immich server did not respond with pong".to_string(),
            ));
        }

        // 2. Server version
        let version_url = self.api_url("/server/version");
        if let Ok(resp) = self.client.get(&version_url).send().await {
            if resp.status().is_success() {
                if let Ok(ver) = resp.json::<ImmichServerVersion>().await {
                    self.server_version =
                        Some(format!("{}.{}.{}", ver.major, ver.minor, ver.patch));
                }
            }
        }

        // 3. Current user info (GET /api/users/me)
        let mut current_user = None;
        let me_url = self.api_url("/users/me");
        if let Ok(resp) = self.client.get(&me_url).send().await {
            if resp.status().is_success() {
                if let Ok(user) = resp.json::<ImmichUser>().await {
                    current_user = Some(user);
                }
            }
        }

        // 4. Populate album cache
        let albums = self.list_albums().await?;
        for album in &albums {
            self.album_cache
                .insert(album.album_name.clone(), album.id.clone());
            self.album_id_to_name
                .insert(album.id.clone(), album.album_name.clone());
        }

        if let Some(user) = current_user {
            self.apply_user(&user);
        }
        self.connected = true;
        self.current_path = "/".to_string();

        info!(
            "Connected to Immich {} ({} albums, user={})",
            self.server_version.as_deref().unwrap_or("unknown"),
            self.album_cache.len(),
            self.account_email.as_deref().unwrap_or("unknown"),
        );
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.album_cache.clear();
        self.album_id_to_name.clear();
        self.account_email = None;
        self.account_id = None;
        self.server_version = None;
        info!("Disconnected from Immich");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let effective_path = self.listed_path(path).to_string();

        let (folder, _filename) = Self::parse_path(&effective_path);

        match folder {
            // Root: list albums + virtual folders
            None => {
                let mut entries = Vec::new();

                // Virtual folders first
                entries.push(RemoteEntry {
                    name: VIRTUAL_ALL_ASSETS.to_string(),
                    path: format!("/{}", VIRTUAL_ALL_ASSETS),
                    is_dir: true,
                    size: 0,
                    modified: None,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: HashMap::new(),
                });

                entries.push(RemoteEntry {
                    name: VIRTUAL_FAVORITES.to_string(),
                    path: format!("/{}", VIRTUAL_FAVORITES),
                    is_dir: true,
                    size: 0,
                    modified: None,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: HashMap::new(),
                });

                // Real albums
                let albums = self.list_albums().await?;
                for album in &albums {
                    // Refresh cache
                    self.album_cache
                        .insert(album.album_name.clone(), album.id.clone());
                    self.album_id_to_name
                        .insert(album.id.clone(), album.album_name.clone());

                    let mut metadata = HashMap::new();
                    metadata.insert("id".to_string(), album.id.clone());
                    metadata.insert("assetCount".to_string(), album.asset_count.to_string());
                    if let Some(ref desc) = album.description {
                        metadata.insert("description".to_string(), desc.clone());
                    }

                    entries.push(RemoteEntry {
                        name: album.album_name.clone(),
                        path: format!("/{}", album.album_name),
                        is_dir: true,
                        size: 0,
                        modified: album.updated_at.clone(),
                        permissions: None,
                        owner: None,
                        group: None,
                        is_symlink: false,
                        link_target: None,
                        mime_type: None,
                        metadata,
                    });
                }

                info!("Listed Immich root: {} entries", entries.len());
                Ok(entries)
            }
            // Inside a folder (album or virtual)
            Some(folder_name) => {
                let path_prefix = format!("/{}", folder_name);
                let items = match folder_name {
                    VIRTUAL_ALL_ASSETS => {
                        self.search_metadata(None, None, SEARCH_PAGE_SIZE).await?
                    }
                    VIRTUAL_FAVORITES => {
                        self.search_metadata(None, Some(true), SEARCH_PAGE_SIZE)
                            .await?
                    }
                    album_title => {
                        let album_id = self.resolve_album_id(album_title).await?;
                        self.get_album_assets(&album_id).await?
                    }
                };

                let entries: Vec<RemoteEntry> = items
                    .iter()
                    .filter(|a| !a.is_trashed)
                    .map(|asset| self.asset_to_remote_entry(asset, &path_prefix))
                    .collect();

                info!("Listed {}: {} items", folder_name, entries.len());
                Ok(entries)
            }
        }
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

        // Validate the path exists
        let (folder, filename) = Self::parse_path(&new_path);
        match folder {
            None => {
                // Root - always valid
            }
            Some(folder_name) => {
                if filename.is_some() {
                    return Err(ProviderError::InvalidPath(
                        "Cannot cd into a file".to_string(),
                    ));
                }
                match folder_name {
                    VIRTUAL_ALL_ASSETS | VIRTUAL_FAVORITES => { /* always valid */ }
                    album_title => {
                        self.resolve_album_id(album_title).await?;
                    }
                }
            }
        }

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
        use futures_util::StreamExt;

        let (_album_id, asset) = self.resolve_asset(remote_path).await?;
        let total_size = asset
            .exif_info
            .as_ref()
            .and_then(|e| e.file_size)
            .unwrap_or(0);

        // GET /api/assets/{id}/original
        let url = self.api_url(&format!("/assets/{}/original", asset.id));
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Download asset"));
        }

        let mut stream = Box::pin(crate::transfer_dag::throttle::throttle_stream(
            response.bytes_stream(),
            crate::transfer_dag::governor::TransferDirection::Download,
        ));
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

        info!("Downloaded {} to {}", remote_path, local_path);
        Ok(())
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        let (_album_id, asset) = self.resolve_asset(remote_path).await?;

        // GET /api/assets/{id}/original
        let url = self.api_url(&format!("/assets/{}/original", asset.id));
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Download asset"));
        }

        // H2: Size-limited download to prevent OOM
        super::response_bytes_with_limit(response, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.upload_asset(local_path, remote_path, on_progress, false)
            .await
    }

    async fn upload_copy(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.upload_asset(local_path, remote_path, on_progress, true)
            .await
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return Err(ProviderError::InvalidPath(
                "Album name cannot be empty".to_string(),
            ));
        }

        // Immich albums are flat - no nested albums
        if trimmed.contains('/') {
            return Err(ProviderError::NotSupported(
                "Immich does not support nested albums".to_string(),
            ));
        }

        // Reject virtual folder names
        if trimmed == VIRTUAL_ALL_ASSETS || trimmed == VIRTUAL_FAVORITES {
            return Err(ProviderError::InvalidPath(format!(
                "'{}' is a reserved virtual folder name",
                trimmed
            )));
        }

        // The server makes a second album of the same title, and a path names
        // only one of them.
        if self
            .list_albums()
            .await?
            .iter()
            .any(|album| album.album_name == trimmed)
        {
            return Err(ProviderError::AlreadyExists(path.to_string()));
        }

        let body = serde_json::json!({
            "albumName": trimmed
        });

        let url = self.api_url("/albums");
        let response = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Create album"));
        }

        let created: ImmichCreateAlbumResponse = response
            .json()
            .await
            .map_http_err(|e| ProviderError::ParseError(format!("Parse create album: {}", e)))?;

        // Update cache
        self.album_cache
            .insert(trimmed.to_string(), created.id.clone());
        self.album_id_to_name
            .insert(created.id.clone(), trimmed.to_string());

        info!("Created album '{}' (id={})", trimmed, created.id);
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let (_album_id, asset) = self.resolve_asset(path).await?;

        // DELETE /api/assets with body { "ids": [...], "force": false }
        let url = self.api_url("/assets");
        let body = serde_json::json!({
            "ids": [asset.id],
            "force": false
        });

        let response = self
            .client
            .delete(&url)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Delete asset"));
        }

        info!("Deleted asset {} (moved to trash)", asset.id);
        Ok(())
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        self.refuse_non_empty_dir(path).await?;
        self.remove_folder_whole(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.remove_folder_whole(path).await
    }

    async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported(
            "Immich does not support renaming assets".to_string(),
        ))
    }

    /// No: there is no rename here, so there is no replace either, and the
    /// callers that need one refuse before they write anything.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let (folder, filename) = Self::parse_path(path);

        match (folder, filename) {
            // Root
            (None, _) => Ok(RemoteEntry {
                name: "/".to_string(),
                path: "/".to_string(),
                is_dir: true,
                size: 0,
                modified: None,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: None,
                metadata: HashMap::new(),
            }),
            // A folder (album or virtual)
            (Some(folder_name), None) => match folder_name {
                VIRTUAL_ALL_ASSETS | VIRTUAL_FAVORITES => Ok(RemoteEntry {
                    name: folder_name.to_string(),
                    path: format!("/{}", folder_name),
                    is_dir: true,
                    size: 0,
                    modified: None,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: HashMap::new(),
                }),
                album_title => {
                    let album_id = self.resolve_album_id(album_title).await?;
                    let mut metadata = HashMap::new();
                    metadata.insert("id".to_string(), album_id);
                    Ok(RemoteEntry {
                        name: album_title.to_string(),
                        path: format!("/{}", album_title),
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
                    })
                }
            },
            // A file inside a folder
            (Some(folder_name), Some(_filename)) => {
                let (_album_id, asset) = self.resolve_asset(path).await?;
                let path_prefix = format!("/{}", folder_name);
                Ok(self.asset_to_remote_entry(&asset, &path_prefix))
            }
        }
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
        let url = self.api_url("/server/ping");
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(ProviderError::ConnectionFailed("Ping failed".to_string()));
        }
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!(
            "Immich v{}",
            self.server_version.as_deref().unwrap_or("unknown")
        ))
    }

    fn supports_thumbnails(&self) -> bool {
        true
    }

    async fn get_thumbnail(&mut self, path: &str) -> Result<String, ProviderError> {
        let (_album_id, asset) = self.resolve_asset(path).await?;

        // GET /api/assets/{id}/thumbnail?size=thumbnail
        let url = self.api_url(&format!("/assets/{}/thumbnail?size=thumbnail", asset.id));

        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "Get thumbnail"));
        }

        let bytes = response
            .bytes()
            .await
            .map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?;

        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(format!("data:image/jpeg;base64,{}", b64))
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

    /// The links that open the album or the photo at `path`. One made before
    /// AeroFTP turned uploads off is listed with edit access: whoever opens it
    /// can add files.
    async fn list_share_links(
        &mut self,
        path: &str,
    ) -> Result<Vec<super::ShareLinkInfo>, ProviderError> {
        let (album, asset) = match Self::parse_path(path) {
            (Some(VIRTUAL_ALL_ASSETS | VIRTUAL_FAVORITES) | None, None) => return Ok(Vec::new()),
            (Some(name), None) => (Some(self.resolve_album_id(name).await?), None),
            _ => (None, Some(self.resolve_asset(path).await?.1.id)),
        };
        let response = self
            .client
            .get(self.api_url("/shared-links"))
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::map_api_error(status, &text, "List share links"));
        }
        let text = response
            .text()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.without_url().to_string()))?;
        let links: Vec<ImmichSharedLink> = serde_json::from_str(&text)
            .map_err(|e| ProviderError::ParseError(super::json_parse_error(&e)))?;
        Ok(links
            .into_iter()
            .filter(|link| match (&album, &asset) {
                (Some(id), _) => link.album.as_ref().is_some_and(|album| album.id == *id),
                (_, Some(id)) => link.assets.iter().any(|asset| asset.id == *id),
                _ => false,
            })
            .filter_map(|link| {
                let stated = link.stated();
                Some(super::ShareLinkInfo {
                    url: format!("{}/share/{}", self.config.base_url, link.key?),
                    id: link.id?,
                    created_at: link.created_at,
                    expires_at: stated.expiry(),
                    password_protected: stated.password,
                    permissions: stated
                        .edit
                        .map(|edit| if edit { "edit" } else { "view" }.to_string()),
                })
            })
            .collect())
    }

    async fn remove_share_link_by_id(
        &mut self,
        _path: &str,
        link_id: &str,
    ) -> Result<(), ProviderError> {
        self.delete_shared_link(Some(link_id)).await
    }

    async fn create_share_link(
        &mut self,
        path: &str,
        options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        let (folder, filename) = Self::parse_path(path);

        // Immich lets visitors upload through a link unless told otherwise.
        let mut body = serde_json::json!({
            "allowDownload": true,
            "allowUpload": false,
            "showMetadata": true
        });
        match (folder, filename) {
            // Sharing an album
            (Some(folder_name), None) => {
                if folder_name == VIRTUAL_ALL_ASSETS || folder_name == VIRTUAL_FAVORITES {
                    return Err(ProviderError::InvalidPath(
                        "Cannot share virtual folders".to_string(),
                    ));
                }
                body["type"] = "ALBUM".into();
                body["albumId"] = self.resolve_album_id(folder_name).await?.into();
            }
            // Sharing an individual asset
            (Some(_folder_name), Some(_fname)) => {
                let (_album_id, asset) = self.resolve_asset(path).await?;
                body["type"] = "INDIVIDUAL".into();
                body["assetIds"] = serde_json::json!([asset.id]);
            }
            (None, _) => {
                return Err(ProviderError::InvalidPath(
                    "Cannot share root directory".to_string(),
                ));
            }
        }
        let asked = super::AskedShareLink::of(&options)?;
        if let Some(pw) = options.sent_password() {
            body["password"] = pw.into();
        }
        if let Some(deadline) = asked.deadline {
            body["expiresAt"] = deadline.to_rfc3339().into();
        }

        let url = self.api_url("/shared-links");
        let response = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            let text = super::share_link_refusal_text(&text, &options);
            return Err(Self::map_api_error(status, &text, "Create share link"));
        }

        let unread = |why: String| {
            ProviderError::Other(format!(
                "Immich made a share link and its answer cannot be read, so check the shared links there: {why}"
            ))
        };
        // Also for a timeout: the link is made, and asking again makes another.
        let answer = match response.text().await {
            Ok(answer) => answer,
            Err(e) => return Err(unread(e.without_url().to_string())),
        };
        let shared: ImmichSharedLink =
            serde_json::from_str(&answer).map_err(|e| unread(super::json_parse_error(&e)))?;

        // The link exists: it is handed out only as Immich states it, with
        // all that was asked.
        let stated = shared.stated();
        match (shared.key, stated.lacks(&asked)) {
            (Some(key), None) => Ok(ShareLinkResult {
                url: format!("{}/share/{}", self.config.base_url, key),
                password: options.sent_password().map(str::to_string),
                expires_at: stated.expiry(),
            }),
            (key, lacking) => {
                let lacking = lacking.filter(|_| key.is_some()).unwrap_or("an address");
                let removed = self.delete_shared_link(shared.id.as_deref()).await;
                Err(super::share_link_refused("Immich", lacking, removed))
            }
        }
    }

    fn supports_find(&self) -> bool {
        true
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // When searching from root, search [All Assets] which contains everything.
        let search_path = if path == "/" || path.is_empty() {
            &format!("/{}", VIRTUAL_ALL_ASSETS)
        } else {
            path
        };
        let all_entries = self.list(search_path).await?;

        let entries: Vec<RemoteEntry> = all_entries
            .into_iter()
            .filter(|e| !e.is_dir)
            .filter(|e| super::matches_find_pattern(&e.name, pattern))
            .collect();

        info!("Find '{}' in {}: {} results", pattern, path, entries.len());
        Ok(entries)
    }

    fn supports_checksum(&self) -> bool {
        true
    }

    async fn checksum(&mut self, path: &str) -> Result<HashMap<String, String>, ProviderError> {
        let (_album_id, asset) = self.resolve_asset(path).await?;
        let mut result = HashMap::new();
        if let Some(ref checksum) = asset.checksum {
            result.insert("sha1".to_string(), checksum.clone());
        }
        Ok(result)
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T09): intentionally NotSupported
        // by design on Immich.
        //
        // The Immich asset upload endpoint
        // (`POST /api/assets`, content type `multipart/form-data` with
        // `assetData` part + sidecar metadata) is a single-shot upload
        // that accepts the complete asset body in one request. The
        // server validates the asset bytes against the
        // `x-immich-checksum` header (SHA-1) on receipt and registers
        // the asset atomically: there is no documented chunked append/
        // commit endpoint, no resumable session URL, and no per-chunk
        // offset write. Additionally Immich rejects non-media payloads
        // (text/archive) with `400 Bad Request` and a literal `{` body
        // - see `providers::immich::upload` for the explicit
        // `NotSupported("Immich accepts only media files...")` mapping.
        //
        // The legacy upload() path already builds the multipart form
        // body with `reqwest::multipart::Form` against the file handle,
        // so large media files do not pin RAM. We leave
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
        let mut provider = ImmichProvider::new(ImmichConfig::new("https://immich.test", "key"));
        for opened in ["/opened", "/other"] {
            provider.current_path = opened.to_string();
            crate::providers::path_resolution_guard::assert_opened_folder(
                crate::providers::ProviderType::Immich,
                opened,
                |path| match ImmichProvider::parse_path(provider.listed_path(path)) {
                    (Some(album), Some(file)) => format!("{album}/{file}"),
                    (album, _) => album.unwrap_or_default().to_string(),
                },
            );
        }
    }

    fn connect_account_for_test(provider: &mut ImmichProvider, account_id: &str) {
        provider.connected = true;
        let user: ImmichUser = serde_json::from_value(serde_json::json!({
            "id": account_id,
            "email": "shared@example.test"
        }))
        .unwrap();
        provider.apply_user(&user);
    }

    #[tokio::test]
    async fn immich_identity_uses_user_id_not_email() {
        let mut provider = ImmichProvider::new(ImmichConfig::new("https://immich.test", "key"));
        assert!(provider.sync_namespace_identity().is_none());

        connect_account_for_test(&mut provider, "user-a");
        let stable = serde_json::json!(["immich", "user-a"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert!(!stable.contains("shared@example.test"));

        connect_account_for_test(&mut provider, "user-a");
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        provider.account_email = Some("renamed@example.test".to_string());
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        connect_account_for_test(&mut provider, "user-b");
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        let user: ImmichUser = serde_json::from_value(serde_json::json!({
            "email": "fallback@example.test"
        }))
        .unwrap();
        provider.apply_user(&user);
        assert!(provider.sync_namespace_identity().is_none());

        provider.disconnect().await.unwrap();
        assert!(provider.account_id.is_none());
        assert!(provider.account_email.is_none());
        assert!(provider.sync_namespace_identity().is_none());
    }

    #[tokio::test]
    async fn immich_failed_reconnect_clears_identity_and_retry_uses_new_account() {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let stage = Arc::new(Mutex::new(1usize));
        let current = stage.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move |uri: axum::http::Uri| {
            let current = current.clone();
            async move {
                let stage = *current.lock().unwrap();
                match (uri.path(), stage) {
                    ("/api/server/ping", _) => {
                        (axum::http::StatusCode::OK, r#"{"res":"pong"}"#).into_response()
                    }
                    ("/api/server/version", _) => (
                        axum::http::StatusCode::OK,
                        r#"{"major":3,"minor":2,"patch":2}"#,
                    )
                        .into_response(),
                    ("/api/users/me", 1) => (
                        axum::http::StatusCode::OK,
                        r#"{"id":"user-a","email":"shared@example.test"}"#,
                    )
                        .into_response(),
                    ("/api/users/me", _) => (
                        axum::http::StatusCode::OK,
                        r#"{"id":"user-b","email":"shared@example.test"}"#,
                    )
                        .into_response(),
                    ("/api/albums", 1 | 3) => (axum::http::StatusCode::OK, "[]").into_response(),
                    ("/api/albums", _) => {
                        (axum::http::StatusCode::UNAUTHORIZED, "expired").into_response()
                    }
                    _ => (axum::http::StatusCode::NOT_FOUND, "unexpected").into_response(),
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ImmichProvider::new(ImmichConfig::new(&origin, "key"));

        provider.connect().await.unwrap();
        assert!(provider.sync_namespace_identity().is_some());
        *stage.lock().unwrap() = 2;
        assert!(provider.connect().await.is_err());
        assert!(!provider.is_connected());
        assert!(provider.account_email().is_none());
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.endpoint_identity().account.is_empty());

        *stage.lock().unwrap() = 3;
        provider.connect().await.unwrap();
        server.abort();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(serde_json::json!(["immich", "user-b"]).to_string().as_str())
        );
        assert_eq!(
            provider.account_email().as_deref(),
            Some("shared@example.test")
        );
    }

    /// A copy asks for the folder of each file: every request made one more
    /// album of the same title.
    #[tokio::test]
    async fn an_album_that_exists_is_not_made_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let made = std::sync::Arc::new(AtomicUsize::new(0));
        let count = made.clone();
        let app = axum::Router::new().route(
            "/api/albums",
            axum::routing::get(|| async { r#"[{"id":"a1","albumName":"Trip","assetCount":3}]"# })
                .post(move || {
                    count.fetch_add(1, Ordering::SeqCst);
                    async { r#"{"id":"a2","albumName":"New"}"# }
                }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider = ImmichProvider::new(ImmichConfig::new(&origin, "key"));
        assert!(matches!(
            provider.mkdir("/Trip").await,
            Err(ProviderError::AlreadyExists(_))
        ));
        assert_eq!(made.load(Ordering::SeqCst), 0);
        provider.mkdir("/New").await.unwrap();
        assert_eq!(made.load(Ordering::SeqCst), 1);
        server.abort();
    }

    /// An Immich 3.x server, in the two respects this file gets wrong.
    ///
    /// Measured against Immich 3.2.2 in a container on 2026-09-19, not copied
    /// from the OpenAPI document: `GET /albums/{id}` answers with `assetCount`
    /// and **no** `assets` key at all, and `POST /search/metadata` paginates
    /// through `page` in the request and `nextPage` in the response, ending on
    /// `null`. `nextCursor` exists in the same object and is null on 3.2.2, so
    /// the page-based walk is the live one rather than the deprecated one.
    mod immich3 {
        use axum::extract::Path;
        use axum::routing::{get, post};
        use axum::Json;
        use serde_json::{json, Value};

        pub(super) struct Server {
            pub base: String,
        }

        /// `pages` is the body of `/search/metadata` per requested page, in
        /// order. A page whose entry is `None` answers 500, which is how the
        /// "pagination stopped halfway" case is stated.
        pub(super) async fn spawn(album_assets: usize, pages: Vec<Option<Value>>) -> Server {
            let pages = std::sync::Arc::new(pages);
            let app = axum::Router::new()
                .route(
                    "/api/albums/{id}",
                    get(move |Path(id): Path<String>| async move {
                        // 3.x shape: assetCount is there, `assets` is not.
                        Json(json!({
                            "id": id,
                            "albumName": "Probe Album",
                            "assetCount": album_assets,
                            "createdAt": "2026-09-19T00:00:00.000Z",
                            "updatedAt": "2026-09-19T00:00:00.000Z",
                        }))
                    }),
                )
                .route(
                    "/api/search/metadata",
                    post(move |body: String| {
                        let pages = std::sync::Arc::clone(&pages);
                        async move {
                            let req: Value = serde_json::from_str(&body).unwrap_or(json!({}));
                            let with_exif = req["withExif"] == json!(true);
                            let page = req["page"].as_u64().unwrap_or(1) as usize;
                            match pages.get(page.saturating_sub(1)) {
                                Some(Some(v)) => {
                                    // As Immich does: `withExif` drops the assets
                                    // with no metadata, and without it there is none.
                                    let mut v = v.clone();
                                    if let Some(items) = v["assets"]["items"].as_array_mut() {
                                        if with_exif {
                                            items.retain(|i| i["exifInfo"].is_object());
                                        } else {
                                            for i in items {
                                                i["exifInfo"] = Value::Null;
                                            }
                                        }
                                    }
                                    (axum::http::StatusCode::OK, Json(v))
                                }
                                Some(None) | None => (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({"message": "boom"})),
                                ),
                            }
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.ok();
            });
            Server {
                base: format!("http://{addr}"),
            }
        }

        /// One page of `/search/metadata`, with a chosen file name per id.
        pub(super) fn page_named(items: &[(&str, &str)], next: Option<&str>) -> Value {
            json!({
                "assets": {
                    "count": items.len(),
                    "total": items.len(),
                    "nextPage": next,
                    "nextCursor": Value::Null,
                    "items": items.iter().map(|(id, name)| json!({
                        "id": id,
                        "originalFileName": name,
                        "type": "IMAGE",
                    })).collect::<Vec<_>>(),
                }
            })
        }

        /// One page of `/search/metadata`, in the shape 3.2.2 answers with.
        pub(super) fn page(ids: &[&str], next: Option<&str>) -> Value {
            json!({
                "assets": {
                    "count": ids.len(),
                    "total": ids.len(),
                    "nextPage": next,
                    "nextCursor": Value::Null,
                    "items": ids.iter().map(|id| json!({
                        "id": id,
                        "originalFileName": format!("{id}.jpg"),
                        "type": "IMAGE",
                    })).collect::<Vec<_>>(),
                }
            })
        }
    }

    /// Immich 3.x holding the photo `a1`, named `beach.jpg`, in the album
    /// `Trip`, beside the empty album `Best`. An upload of its bytes answers
    /// `duplicate`, as Immich does. Returns the base URL and the albums that
    /// were given an asset.
    async fn immich_holding_one_photo(
        refused: Option<&'static str>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use axum::extract::Path;
        use axum::routing::{get, post, put};
        use axum::Json;
        use serde_json::{json, Value};
        let photo = || json!({"id": "a1", "originalFileName": "beach.jpg", "type": "IMAGE"});
        let added = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (in_albums, listed) = (added.clone(), added.clone());
        let app = axum::Router::new()
            .route(
                "/api/albums",
                get(|| async {
                    Json(json!([
                        {"id": "trip", "albumName": "Trip", "assetCount": 1},
                        {"id": "best", "albumName": "Best", "assetCount": 0},
                    ]))
                }),
            )
            .route(
                "/api/search/metadata",
                post(move |Json(asked): Json<Value>| async move {
                    let album = asked["albumIds"][0]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let holds = album == "trip" || listed.lock().unwrap().contains(&album);
                    let items: Vec<Value> = holds.then(photo).into_iter().collect();
                    Json(json!({"assets": {"items": items, "nextPage": null}}))
                }),
            )
            .route(
                "/api/assets",
                post(|_: axum::body::Bytes| async {
                    Json(json!({"id": "a1", "status": "duplicate"}))
                }),
            )
            .route(
                "/api/assets/{id}",
                get(move || async move { Json(photo()) }),
            )
            .route("/api/assets/{id}/original", get(|| async { "photo bytes" }))
            .route(
                "/api/albums/{id}/assets",
                put(move |Path(album): Path<String>| async move {
                    in_albums.lock().unwrap().push(album);
                    Json(json!([match refused {
                        None => json!({"id": "a1", "success": true}),
                        Some(error) => json!({"id": "a1", "success": false, "error": error}),
                    }]))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        (base, added)
    }

    #[tokio::test]
    async fn copy_needs_the_album_to_accept_the_asset() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "photo bytes").unwrap();
        let copy = async |refused| {
            let (base, _) = immich_holding_one_photo(Some(refused)).await;
            let mut provider = ImmichProvider::new(ImmichConfig::new(&base, "KEY"));
            provider.connected = true;
            provider
                .upload_copy(file.path().to_str().unwrap(), "/Best/beach.jpg", None)
                .await
        };
        assert!(matches!(
            copy("no_permission").await,
            Err(ProviderError::TransferFailed(_))
        ));
        // The album has it already: the copy asked for is there.
        copy("duplicate").await.expect("already in the album");
    }

    /// Requested 279: Immich answers the upload that ends a copy with the
    /// photo it already holds, and the copy was reported as made. It is one
    /// only where the photo then shows under the name asked for; a refused
    /// copy adds the photo to no album.
    #[tokio::test]
    async fn a_copy_immich_did_not_make_is_not_reported_as_made() {
        use crate::transfer_dag_single_file::{execute_copy_dag, CopyProviderHandle};
        for (to, made) in [
            ("/Trip/beach copy.jpg", false),
            ("/Best/other.jpg", false),
            ("/[Favorites]/beach.jpg", false),
            ("/beach.jpg", false),
            ("/Best/beach.jpg", true),
        ] {
            let (base, added) = immich_holding_one_photo(None).await;
            let mut provider = ImmichProvider::new(ImmichConfig::new(&base, "KEY"));
            provider.connected = true;
            let source = provider.stat("/Trip/beach.jpg").await;
            assert!(source.is_ok(), "setup, source: {source:?}");
            let shared = std::sync::Arc::new(tokio::sync::Mutex::new(
                Box::new(provider) as Box<dyn StorageProvider>
            ));
            let outcome = execute_copy_dag(
                CopyProviderHandle::required(shared.clone()),
                "/Trip/beach.jpg".to_string(),
                to.to_string(),
                std::sync::Arc::new(crate::transfer_dag::NoopDagObserver),
            )
            .await;
            assert_eq!(outcome.is_ok(), made, "{to}: {outcome:?}");
            let added = added.lock().unwrap().clone();
            if made {
                assert_eq!(added, ["best"], "{to}");
                let shown = shared.lock().await.stat(to).await;
                assert!(shown.is_ok(), "{to}: {shown:?}");
            } else {
                let error = outcome.unwrap_err();
                assert!(
                    matches!(&error, ProviderError::NotSupported(m)
                        if m.contains("beach.jpg") && m.contains("nothing was copied")),
                    "{to}: {error:?}"
                );
                assert!(added.is_empty(), "{to}: added to {added:?}");
            }
        }
    }

    /// The other half of Requested 279: an upload of a photo that is already
    /// there keeps succeeding, or a sync would fail on every run.
    #[tokio::test]
    async fn an_upload_of_a_photo_already_there_still_succeeds() {
        let (base, added) = immich_holding_one_photo(None).await;
        let mut provider = ImmichProvider::new(ImmichConfig::new(&base, "KEY"));
        provider.connected = true;
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), "photo bytes").unwrap();
        for to in ["/Best/beach.jpg", "/Best/other.jpg"] {
            let outcome = provider
                .upload(local.path().to_str().unwrap(), to, None)
                .await;
            assert!(outcome.is_ok(), "{to}: {outcome:?}");
        }
        assert_eq!(*added.lock().unwrap(), ["best", "best"]);
    }

    /// There is no rename here, so a replace could only fail after a caller
    /// staged its temporary. The answer is no, so those callers (CLI `edit`, MCP
    /// `remote_edit`, the crypt marker paths) refuse before they write.
    #[tokio::test]
    async fn immich_does_not_claim_an_atomic_replace() {
        let mut p = ImmichProvider::new(ImmichConfig::new("http://127.0.0.1", "KEY"));
        assert!(!p.supports_atomic_replace().await.unwrap());
    }

    #[tokio::test]
    async fn an_album_on_immich_3x_is_not_empty() {
        // The album holds one asset and the 3.x album endpoint does not carry
        // it. Reading `assets` off that response yields an empty album while
        // the same response says `assetCount: 1`, which is the silent half of
        // this defect: nothing errors and nobody is told.
        let srv = immich3::spawn(1, vec![Some(immich3::page(&["a1"], None))]).await;
        let provider = ImmichProvider::new(ImmichConfig::new(&srv.base, "KEY"));

        let assets = provider
            .get_album_assets("album-1")
            .await
            .expect("read album");

        assert_eq!(
            assets.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["a1"],
            "an album with one asset must not read as empty"
        );
    }

    #[tokio::test]
    async fn a_name_that_is_not_in_this_album_is_not_taken_from_another() {
        // The album holds `other.jpg`; the library also holds `wanted.jpg`,
        // somewhere else. Answering with the library's copy would make
        // `delete` remove a file the caller never named.
        let srv = immich3::spawn(
            1,
            vec![Some(immich3::page_named(&[("a1", "other.jpg")], None))],
        )
        .await;
        let mut provider = ImmichProvider::new(ImmichConfig::new(&srv.base, "KEY"));
        provider
            .album_cache
            .insert("Probe Album".to_string(), "album-1".to_string());

        let result = provider.resolve_asset("Probe Album/wanted.jpg").await;

        assert!(
            matches!(result, Err(ProviderError::NotFound(_))),
            "a name absent from this album must not be resolved from elsewhere, got {:?}",
            result.map(|(_, a)| a.id)
        );
    }

    #[tokio::test]
    async fn one_of_two_photos_of_the_same_name_is_not_picked() {
        let same = [("a1", "IMG_0001.jpg"), ("a2", "IMG_0001.jpg")];
        let mut trashed = immich3::page_named(&same, None);
        trashed["assets"]["items"][0]["isTrashed"] = serde_json::json!(true);
        for (page, wanted) in [
            (immich3::page_named(&same, None), None),
            (trashed, Some("a2")),
        ] {
            let srv = immich3::spawn(2, vec![Some(page)]).await;
            let mut provider = ImmichProvider::new(ImmichConfig::new(&srv.base, "KEY"));
            provider
                .album_cache
                .insert("Probe Album".to_string(), "album-1".to_string());
            let found = provider.resolve_asset("Probe Album/IMG_0001.jpg").await;
            match wanted {
                Some(id) => assert_eq!(found.unwrap().1.id, id),
                None => assert!(matches!(found, Err(ProviderError::Other(_))), "{found:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_photo_that_moved_to_the_next_page_is_listed_once() {
        let mut first = immich3::page(&["a", "b"], Some("2"));
        first["assets"]["items"][1]["exifInfo"] = serde_json::json!({"fileSizeInByte": 7});
        let moved = immich3::page(&["b", "c"], None);
        let srv = immich3::spawn(3, vec![Some(first), Some(moved)]).await;
        let provider = ImmichProvider::new(ImmichConfig::new(&srv.base, "KEY"));

        let assets = provider.get_album_assets("album-1").await.unwrap();

        let ids: Vec<_> = assets.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        let size = assets[1].exif_info.as_ref().and_then(|e| e.file_size);
        assert_eq!(size, Some(7));
    }

    /// A photo whose metadata Immich has not read yet has no size to give. It is
    /// still in the listing: `sync --delete` would take it for an orphan.
    #[tokio::test]
    async fn a_photo_without_metadata_stays_in_the_listing() {
        let mut first = immich3::page(&["read", "waiting"], Some("2"));
        first["assets"]["items"][0]["exifInfo"] = serde_json::json!({"fileSizeInByte": 1234});
        let mut last = immich3::page(&["later"], None);
        last["assets"]["items"][0]["exifInfo"] = serde_json::json!({"fileSizeInByte": 5678});
        let srv = immich3::spawn(3, vec![Some(first), Some(last)]).await;
        let provider = ImmichProvider::new(ImmichConfig::new(&srv.base, "KEY"));

        let assets = provider.get_album_assets("album-1").await.unwrap();

        let listed: Vec<_> = assets
            .iter()
            .map(|a| provider.asset_to_remote_entry(a, "/Probe Album"))
            .map(|e| (e.name, e.size))
            .collect();
        assert_eq!(
            listed,
            [("read.jpg", 1234), ("waiting.jpg", 0), ("later.jpg", 5678)]
                .map(|(name, size)| (name.to_string(), size))
        );
    }

    #[tokio::test]
    async fn a_listing_follows_next_page_to_the_end() {
        // Three pages of one item each, the last with `nextPage: null`. A
        // reader that sends `page: 1` and stops sees a third of the library
        // and cannot tell it from the whole of it.
        let srv = immich3::spawn(
            0,
            vec![
                Some(immich3::page(&["a1"], Some("2"))),
                Some(immich3::page(&["a2"], Some("3"))),
                Some(immich3::page(&["a3"], None)),
            ],
        )
        .await;
        let provider = ImmichProvider::new(ImmichConfig::new(&srv.base, "KEY"));

        let items = provider
            .search_metadata(None, None, 1)
            .await
            .expect("search");

        assert_eq!(
            items.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["a1", "a2", "a3"],
            "every page must be read, not just the first"
        );
    }

    #[tokio::test]
    async fn a_listing_that_cannot_finish_is_an_error_and_not_a_short_list() {
        // The second page fails. Returning the first page here would hand a
        // caller a list that looks complete: `sync --delete` then treats
        // everything missing from it as an orphan. The run must fail instead.
        let srv = immich3::spawn(0, vec![Some(immich3::page(&["a1"], Some("2"))), None]).await;
        let provider = ImmichProvider::new(ImmichConfig::new(&srv.base, "KEY"));

        let result = provider.search_metadata(None, None, 1).await;

        assert!(
            result.is_err(),
            "a listing cut short must not be returned as if it were whole, got {:?}",
            result.map(|v| v.len())
        );
    }

    #[tokio::test]
    async fn the_api_key_never_follows_a_redirect_to_another_origin() {
        let fx = crate::providers::redirect_policy::fixture::spawn("x-api-key").await;
        let provider = ImmichProvider::new(ImmichConfig::new("http://127.0.0.1", "IMMICH-KEY"));

        let response = provider.client.get(&fx.cross).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert!(
            !fx.secret_leaked(),
            "x-api-key was replayed to another origin"
        );
        assert!(!fx.other_origin_reached());

        let response = provider.client.get(&fx.same).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(fx.same_origin_got_secret());
    }

    #[test]
    fn immich_config_new_strips_trailing_slash_from_base_url() {
        let c = ImmichConfig::new("https://photos.example.com/", "api-key");
        assert_eq!(c.base_url, "https://photos.example.com");
        assert_eq!(c.api_key, "api-key");

        let c2 = ImmichConfig::new("https://photos.example.com", "k");
        assert_eq!(c2.base_url, "https://photos.example.com");
    }

    #[test]
    fn api_url_appends_api_prefix_to_base_url() {
        let p = ImmichProvider::new(ImmichConfig::new("https://photos.example.com", "k"));
        assert_eq!(
            p.api_url("/albums"),
            "https://photos.example.com/api/albums"
        );
        assert_eq!(p.api_url(""), "https://photos.example.com/api");
    }

    #[test]
    fn parse_path_splits_virtual_folder_from_filename() {
        assert_eq!(ImmichProvider::parse_path("/"), (None, None));
        assert_eq!(ImmichProvider::parse_path(""), (None, None));
        assert_eq!(
            ImmichProvider::parse_path("/Vacation"),
            (Some("Vacation"), None)
        );
        assert_eq!(
            ImmichProvider::parse_path("/Vacation/photo.jpg"),
            (Some("Vacation"), Some("photo.jpg"))
        );
        assert_eq!(
            ImmichProvider::parse_path("/[All Assets]/photo.jpg"),
            (Some("[All Assets]"), Some("photo.jpg"))
        );
    }

    #[test]
    fn map_api_error_routes_to_provider_error_variants() {
        use reqwest::StatusCode;
        assert!(matches!(
            ImmichProvider::map_api_error(StatusCode::UNAUTHORIZED, "nope", "login"),
            ProviderError::AuthenticationFailed(_)
        ));
        assert!(matches!(
            ImmichProvider::map_api_error(StatusCode::FORBIDDEN, "denied", "op"),
            ProviderError::PermissionDenied(_)
        ));
        assert!(matches!(
            ImmichProvider::map_api_error(StatusCode::NOT_FOUND, "gone", "get"),
            ProviderError::NotFound(_)
        ));
        assert!(matches!(
            ImmichProvider::map_api_error(StatusCode::INTERNAL_SERVER_ERROR, "boom", "op"),
            ProviderError::ConnectionFailed(_)
        ));
        assert!(matches!(
            ImmichProvider::map_api_error(StatusCode::TOO_MANY_REQUESTS, "slow down", "x"),
            ProviderError::Other(_)
        ));
        assert!(matches!(
            ImmichProvider::map_api_error(StatusCode::BAD_REQUEST, "bad", "op"),
            ProviderError::Other(_)
        ));
    }

    #[test]
    fn device_asset_id_is_deterministic_and_depends_on_size() {
        let a = ImmichProvider::device_asset_id("photo.jpg", 1024);
        let b = ImmichProvider::device_asset_id("photo.jpg", 1024);
        assert_eq!(a, b, "same inputs must produce same id");
        // sha256 hex is 64 chars
        assert_eq!(a.len(), 64);
        let c = ImmichProvider::device_asset_id("photo.jpg", 2048);
        assert_ne!(a, c, "different size must change hash");
        let d = ImmichProvider::device_asset_id("other.jpg", 1024);
        assert_ne!(a, d, "different name must change hash");
    }

    /// Row 4: the whole 5xx range (not just 500) routes to ConnectionFailed,
    /// and the mapped error carries the caller context + sanitized body so
    /// the surfaced message is actionable.
    #[test]
    fn map_api_error_covers_5xx_boundary_and_message_contract() {
        use reqwest::StatusCode;
        for code in [502u16, 503, 599] {
            let status = StatusCode::from_u16(code).unwrap();
            assert!(
                matches!(
                    ImmichProvider::map_api_error(status, "boom", "op"),
                    ProviderError::ConnectionFailed(_)
                ),
                "HTTP {code} must map to ConnectionFailed"
            );
        }

        // Context + body flow into the message (no Debug dependency).
        if let ProviderError::NotFound(m) =
            ImmichProvider::map_api_error(StatusCode::NOT_FOUND, "missing asset", "Get asset")
        {
            assert!(m.contains("Get asset"), "context preserved");
            assert!(m.contains("missing asset"), "body preserved");
        } else {
            panic!("404 must map to NotFound");
        }

        // 429 explicitly labels the rate-limit case.
        if let ProviderError::Other(m) =
            ImmichProvider::map_api_error(StatusCode::TOO_MANY_REQUESTS, "slow", "List")
        {
            assert!(m.contains("Rate limited"));
        } else {
            panic!("429 must map to Other");
        }
    }
}

// SECVAL-B (2026-09-19), lead 8: what `starts_with("http")` lets through, and
// what reqwest then does with it. No request can reach the network here: the
// hosts are `.invalid` and every non-http(s) URL is refused before a socket.
#[cfg(test)]
mod secval_b_tests {
    use super::*;

    fn cfg(host: &str) -> ProviderConfig {
        ProviderConfig {
            name: "t".into(),
            provider_type: ProviderType::Immich,
            host: host.into(),
            port: None,
            username: None,
            password: Some("k".into()),
            initial_path: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn lead8_host_forms() {
        // Parser only: no request is built or sent.
        let accepted = [
            ("http://127.0.0.1:9", "http://127.0.0.1:9"),
            ("https://photos.invalid", "https://photos.invalid"),
            ("photos.invalid", "https://photos.invalid"),
            ("http-evil.invalid", "https://http-evil.invalid"),
            ("httpd.secval.invalid", "https://httpd.secval.invalid"),
            ("HTTPS://upper.invalid", "https://upper.invalid"),
        ];
        for (host, expected) in accepted {
            let config = ImmichConfig::from_provider_config(&cfg(host))
                .unwrap_or_else(|e| panic!("{host} rejected: {e}"));
            assert_eq!(
                config.base_url.trim_end_matches('/'),
                expected,
                "base_url for {host}"
            );
        }
        for host in [
            "httpx://secval.invalid",
            "ftp://secval.invalid",
            "https://",
            "http://bad host",
        ] {
            assert!(
                ImmichConfig::from_provider_config(&cfg(host)).is_err(),
                "{host} must be refused"
            );
        }
    }
}

#[cfg(test)]
mod share_link_tests {
    use super::super::share_link_double::{count, refused_for, restricted, serve, Calls};
    use super::*;
    use serde_json::{json, Value};

    const LINKS: &str = "/api/shared-links";

    /// Immich with the album `Trip`, in the shape of the live answers of
    /// 2027-01-01 (3.4.2): it states password, expiry and whether the link
    /// takes uploads, which it does unless told otherwise. `strays` changes
    /// the link it makes.
    async fn immich(strays: fn(&mut Value), delete_fails: bool) -> (ImmichProvider, Calls) {
        let (base, calls) = serve(move |method, asked, sent| match (method, asked) {
            ("GET", "/api/albums") => (
                200,
                r#"[{"id":"al1","albumName":"Trip","assetCount":1}]"#.into(),
            ),
            ("POST", LINKS) => {
                let mut link = json!({
                    "id": "link-1", "key": "SecretKey", "type": "ALBUM",
                    "password": sent["password"], "expiresAt": sent["expiresAt"],
                    "allowUpload": sent["allowUpload"].as_bool().unwrap_or(true),
                    "allowDownload": true, "slug": null,
                });
                strays(&mut link);
                if link["cut"] == true {
                    return (201, r#"{"id":"link-1","key":"SecretKey""#.into());
                }
                if link["refused"] == true {
                    let refusal = json!({ "message": format!("no to {}", sent["password"]) });
                    return (400, refusal.to_string());
                }
                (201, link.to_string())
            }
            ("GET", LINKS) => {
                let link = |id: &str, album: Value, assets: Value, upload: bool| {
                    json!({
                        "id": id, "key": format!("SecretKey-{id}"), "password": null,
                        "expiresAt": null, "createdAt": "2026-12-01T10:00:00.000Z",
                        "allowUpload": upload, "album": album, "assets": assets,
                    })
                };
                let trip = json!({ "id": "al1" });
                let links = json!([
                    link("link-1", trip.clone(), json!([]), true),
                    link("link-2", json!({ "id": "al2" }), json!([]), true),
                    link("link-3", trip, json!([]), false),
                    link("link-4", Value::Null, json!([{ "id": "as1" }]), true),
                ]);
                (200, links.to_string())
            }
            ("DELETE", "/api/shared-links/link-1") if !delete_fails => (204, String::new()),
            _ => (500, "{}".into()),
        })
        .await;
        (ImmichProvider::new(ImmichConfig::new(&base, "key")), calls)
    }

    /// The expiry asked for was reported as the one the link has.
    #[tokio::test]
    async fn the_expiry_reported_is_the_one_immich_states() {
        // Ten minutes before the one asked for.
        let sooner = |link: &mut Value| {
            let asked = link["expiresAt"].as_str().expect("an expiry was sent");
            let asked = chrono::DateTime::parse_from_rfc3339(asked).expect("RFC 3339");
            let sooner = asked - chrono::Duration::minutes(10);
            link["expiresAt"] = sooner.to_rfc3339().into();
        };
        let (mut immich, calls) = immich(sooner, false).await;
        let end = chrono::Utc::now() + chrono::Duration::days(7);
        let made = immich
            .create_share_link("/Trip", restricted(None))
            .await
            .expect("a link with all that was asked");
        assert!(made.url.ends_with("/share/SecretKey"), "{}", made.url);
        let ends = made.expires_at.expect("the expiry");
        let ends = chrono::DateTime::parse_from_rfc3339(&ends).expect(&ends);
        assert!(ends < end - chrono::Duration::minutes(5), "{ends}");
        assert_eq!(count(&calls, "DELETE /api/shared-links/link-1"), 0);
    }

    /// A link made when Immich was not told otherwise takes uploads from
    /// whoever opens it, and nothing here showed it or could remove it.
    #[tokio::test]
    async fn the_links_of_an_album_are_listed_and_removed_one_by_one() {
        let (mut immich, calls) = immich(|_| {}, false).await;
        let listed = immich.list_share_links("/Trip").await.expect("listed");
        let shown: Vec<_> = listed
            .iter()
            .map(|link| (link.id.as_str(), link.permissions.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [("link-1", Some("edit")), ("link-3", Some("view"))],
            "only this album's, and which of them takes uploads"
        );
        assert!(listed[0].url.ends_with("/share/SecretKey-link-1"));
        immich
            .remove_share_link_by_id("/Trip", "link-1")
            .await
            .expect("removed");
        assert_eq!(count(&calls, "DELETE /api/shared-links/link-1"), 1);
        for id in ["../albums/al1", ""] {
            let refused = immich.remove_share_link_by_id("/Trip", id).await;
            refused.expect_err("not a link id");
        }
        let removals = calls.lock().unwrap().clone();
        let removals = removals.iter().filter(|call| call.contains("DELETE "));
        assert_eq!(removals.count(), 1, "nothing is sent for what is no id");
        for folder in ["/", VIRTUAL_ALL_ASSETS, VIRTUAL_FAVORITES] {
            let none = immich.list_share_links(folder).await.expect(folder);
            assert!(none.is_empty(), "{folder}");
        }
    }

    /// An empty password is none, and was reported as one.
    #[tokio::test]
    async fn an_empty_password_is_not_reported_as_one() {
        let (mut immich, _) = immich(|_| {}, false).await;
        let asked = ShareLinkOptions {
            password: Some(String::new()),
            ..Default::default()
        };
        let made = immich.create_share_link("/Trip", asked).await;
        assert_eq!(made.expect("a plain link").password, None);
    }

    /// The link is there and open, and the error did not say so.
    #[tokio::test]
    async fn an_answer_that_cannot_be_read_says_that_a_link_was_made() {
        let (mut immich, _) = immich(|link| link["cut"] = true.into(), false).await;
        let outcome = immich.create_share_link("/Trip", restricted(None)).await;
        let error = refused_for(outcome, "Immich made a share link");
        assert!(error.contains("check the shared links there"), "{error}");
        assert!(!error.contains("SecretKey"), "{error}");
    }

    /// It was handed out as the restricted link asked for, unread, and a
    /// link made to look at photos took uploads from whoever opened it.
    #[tokio::test]
    async fn a_link_without_what_was_asked_is_removed_and_refused() {
        type Case = (fn(&mut Value), &'static str);
        let cases: [Case; 7] = [
            (|link| link["password"] = Value::Null, "the password"),
            (|link| link["password"] = "".into(), "the password"),
            (|link| link["expiresAt"] = Value::Null, "the expiry"),
            (
                |link| link["expiresAt"] = "2099-01-01T00:00:00.000Z".into(),
                "the expiry",
            ),
            (|link| link["allowUpload"] = true.into(), "view-only access"),
            (|link| link["allowUpload"] = Value::Null, "view-only access"),
            (|link| link["key"] = Value::Null, "an address"),
        ];
        for (strays, lacking) in cases {
            for delete_fails in [false, true] {
                let (mut immich, calls) = immich(strays, delete_fails).await;
                let outcome = immich.create_share_link("/Trip", restricted(None)).await;
                let refused = refused_for(outcome, lacking);
                assert_eq!(
                    refused.contains("remove it in Immich"),
                    delete_fails,
                    "{refused}"
                );
                assert_eq!(
                    count(&calls, "DELETE /api/shared-links/link-1"),
                    1,
                    "{lacking}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_plain_link_has_no_expiry_and_takes_no_uploads() {
        let (mut immich, calls) = immich(
            |link| assert_eq!(link["allowUpload"], false, "visitors could upload"),
            false,
        )
        .await;
        let made = immich
            .create_share_link("/Trip", ShareLinkOptions::default())
            .await
            .expect("a plain link");
        assert_eq!((made.password, made.expires_at), (None, None));
        assert_eq!(count(&calls, &format!("POST {LINKS}")), 1);
    }

    #[tokio::test]
    async fn a_refusal_that_quotes_the_password_is_not_shown() {
        let (mut immich, _) = immich(|link| link["refused"] = true.into(), false).await;
        refused_for(
            immich.create_share_link("/Trip", restricted(None)).await,
            "no to",
        );
    }
}
