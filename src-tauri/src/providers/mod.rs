//! Storage Providers Module
//!
//! This module provides a unified abstraction layer for different storage backends.
//! All providers implement the `StorageProvider` trait, allowing the application
//! to work with FTP, WebDAV, S3, and other storage systems through a common interface.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────┐
//! │              StorageProvider Trait                       │
//! │    connect, list, upload, download, mkdir, etc.          │
//! └─────────────────────────────────────────────────────────┘
//!                           │
//!    ┌──────┬───────┬───────┼───────┬────────┬────────┐
//!    ▼      ▼       ▼       ▼       ▼        ▼        ▼
//! ┌─────┐┌──────┐┌──────┐┌─────┐┌────────┐┌────────┐┌──────┐
//! │ FTP ││ SFTP ││WebDAV││ S3  ││ GDrive ││Dropbox ││ MEGA │
//! └─────┘└──────┘└──────┘└─────┘└────────┘└────────┘└──────┘
//! ```

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

pub mod atomic_write;
pub mod azure;
pub mod b2;
pub mod box_provider;
pub mod bulk;
pub mod checksum_matrix;
pub mod cloudinary;
pub(crate) mod commit_message;
pub mod content_check;
pub mod copy_stop;
pub mod directory;
pub mod dosya;
pub mod drime_cloud;
pub mod dropbox;
pub mod filelu;
pub mod filen;
pub mod fourshared;
pub mod ftp;
#[cfg(test)]
mod ftp_folder_copy_tests;
pub mod ftp_listing;
pub mod ftp_site;
pub mod ftp_site_template;
pub mod github;
pub mod gitlab;
pub mod google_drive;
pub mod google_photos;
pub mod http_limits;
pub mod http_retry;
pub mod imagekit;
pub mod immich;
pub mod internxt;
pub mod jottacloud;
pub mod kdrive;
pub mod koofr;
pub mod mega;
pub mod mega_crypto;
pub mod mega_df;
pub mod mega_native;
pub mod mtp;
pub mod multi_thread;
pub mod oauth1;
pub mod oauth2;
pub mod onedrive;
pub mod opendrive;
#[cfg(test)]
mod path_resolution_guard;
pub mod pcloud;
pub mod peer;
#[cfg(test)]
pub(crate) mod probe_fake;
pub mod proton;
#[cfg(feature = "proton-native")]
pub mod proton_native;
pub mod redirect_policy;
pub mod retry_after;
pub mod s3;
pub(crate) mod s3_delta;
pub mod s3_delta_baseline;
pub mod s3_delta_plan;
pub(crate) mod s3_vendor_limits;
pub mod scp;
pub mod seen_local;
pub mod served_file;
pub mod server_copy_progress;
pub mod sftp;
#[cfg(test)]
mod share_link_capability_guard;
#[cfg(test)]
mod share_link_double;
pub mod shell_quote;
pub mod sts;
pub mod swift;
pub(crate) mod temp_reservation;
pub mod totp_helper;
pub mod tpslimit;
pub mod twake;
pub mod types;
pub mod upload_cursor;
pub mod upload_progress;
pub mod upload_source;
pub mod uploadcare;
#[cfg(test)]
mod url_text_guard;
pub mod volume_id;
pub mod webdav;
pub mod xml_text;
pub mod yandex_disk;
pub mod zoho_workdrive;

/// User-Agent sent with every HTTP request (auto-derived from Cargo.toml version).
/// Used by all providers that make HTTP calls (S3, OAuth, REST APIs).
pub const AEROFTP_USER_AGENT: &str = concat!("AeroFTP/", env!("CARGO_PKG_VERSION"));

/// User-Agent sent by the shared WebDAV client (major version only).
/// pCloud and other WebDAV servers fingerprint the User-Agent as a device
/// identifier: a full version string (`AeroFTP/3.8.1`) makes every app update
/// register as a new device and forces a fresh email re-approval. Pinning to
/// the major version (`AeroFTP/3`) keeps the device stable across patch and
/// minor releases. `CARGO_PKG_VERSION_MAJOR` is provided by cargo at compile time.
pub const AEROFTP_WEBDAV_USER_AGENT: &str = concat!("AeroFTP/", env!("CARGO_PKG_VERSION_MAJOR"));

/// How a profile signs in to Proton Drive's native client, in the words of
/// every message that asks for it: the app's button and the CLI command, both,
/// so a message never sends a CLI user to a GUI they may not have, or the
/// reverse. A macro, so constant texts can `concat!` it. It lives here, not in
/// `proton_native`, because code built without the `proton-native` feature
/// (the rclone import) compiles texts that name it too.
macro_rules! proton_sign_in_hint {
    () => {
        "sign in with Proton in the AeroFTP app, or run `aeroftp-cli proton sign-in <profile>`"
    };
}
pub(crate) use proton_sign_in_hint;

/// [`proton_sign_in_hint!`] for texts built at run time.
pub const PROTON_SIGN_IN_HINT: &str = proton_sign_in_hint!();

pub use server_copy_progress::{NoopServerCopyObserver, ServerCopyJob, ServerCopyObserver};
pub use types::*;
// GAP-A01: retry infrastructure ready: integration into providers deferred to v2.5.0
pub use azure::AzureProvider;
pub use b2::B2Provider;
pub use box_provider::BoxProvider;
pub use cloudinary::CloudinaryProvider;
pub use dosya::DosyaProvider;
pub use drime_cloud::DrimeCloudProvider;
pub use dropbox::DropboxProvider;
pub use filelu::FileLuProvider;
pub use filen::FilenProvider;
pub use fourshared::FourSharedProvider;
pub use ftp::FtpProvider;
pub use github::GitHubProvider;
pub use gitlab::GitLabProvider;
pub use google_drive::GoogleDriveProvider;
pub use google_photos::GooglePhotosProvider;
#[allow(unused_imports)]
pub use http_retry::{
    send_rebuilt_on_connect_failure, send_with_retry, send_with_retry_replayable, HttpRetryConfig,
};
pub use imagekit::ImageKitProvider;
pub use immich::ImmichProvider;
pub use internxt::InternxtProvider;
pub use jottacloud::JottacloudProvider;
pub use kdrive::KDriveProvider;
pub use koofr::KoofrProvider;
pub use mega::MegaCmdProvider;
pub use mega_native::MegaNativeProvider;
pub use mtp::{
    fingerprint_equal, list_mtp_devices, match_live_device_id, mtp_device_fingerprint, MtpProvider,
};
pub use oauth2::{OAuth2Manager, OAuthConfig, OAuthProvider};
pub use onedrive::OneDriveProvider;
pub use opendrive::OpenDriveProvider;
pub use pcloud::PCloudProvider;
pub use peer::PeerProvider;
pub use proton::{ProtonCliProvider, ProtonConfig, ProtonConnectionMode};
pub use s3::S3Provider;
pub use sftp::SftpProvider;
pub use swift::SwiftProvider;
pub use twake::TwakeProvider;
pub use uploadcare::UploadcareProvider;
pub use webdav::WebDavProvider;
pub use yandex_disk::YandexDiskProvider;
pub use zoho_workdrive::ZohoWorkdriveProvider;

use async_trait::async_trait;
use serde::Serialize;
use std::collections::HashMap;

/// Match a filename against a find pattern.
/// Supports glob patterns (`*`, `?`, `[`) via globset, falls back to
/// case-insensitive substring match for plain strings like "report".
pub fn matches_find_pattern(name: &str, pattern: &str) -> bool {
    let is_glob = pattern.contains('*') || pattern.contains('?') || pattern.contains('[');
    if is_glob {
        if let Ok(glob) = globset::Glob::new(pattern) {
            glob.compile_matcher().is_match(name)
        } else {
            // Invalid glob: fall back to substring
            name.to_lowercase().contains(&pattern.to_lowercase())
        }
    } else {
        name.to_lowercase().contains(&pattern.to_lowercase())
    }
}

/// Results a search returns, as the providers that walk their own tree do. A
/// caller that gets this many cannot tell whether there are more, and says so.
pub const FIND_RESULT_LIMIT: usize = 500;

/// Folders a search lists before it gives up. The provider is held while it
/// walks, and a search with few matches would otherwise read a whole account.
const FIND_FOLDER_LIMIT: usize = 20_000;

/// How long a walk goes on starting new listings. The provider is held while it
/// walks, so the commands behind it wait. Checked between listings: a listing cut
/// halfway could leave a session unusable, and each is bounded by its provider.
const FIND_WALK_BUDGET: std::time::Duration = std::time::Duration::from_secs(600);

/// One absolute root for the walk and the listing, with `.` and `..` resolved.
fn search_root(start: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{start}/{path}")
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in joined.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    format!("/{}", segments.join("/"))
}

/// Whether a failed listing speaks about that folder alone. Anything else would
/// fail the folders after it too, and a partial result would read as a complete
/// one: a lost connection or expired sign-in, and a server or generic error, the
/// variants several providers give to a 401 or a 429.
fn listing_failure_is_the_folders(error: &ProviderError) -> bool {
    matches!(
        error,
        ProviderError::NotFound(_)
            | ProviderError::PermissionDenied(_)
            | ProviderError::InvalidPath(_)
            | ProviderError::ParseError(_)
    )
}

/// Search under `path` by walking its listings, so every hit is under `path`
/// and carries the path `list` gives it, which a caller may go on to delete.
/// The folder searched failing, or a failure that is not about one folder, is
/// an error, not an empty or partial result. A subfolder that cannot be listed
/// is skipped with a warning, and a link is not followed.
pub(crate) async fn find_by_walk<P>(
    provider: &mut P,
    path: &str,
    pattern: &str,
) -> Result<Vec<RemoteEntry>, ProviderError>
where
    P: StorageProvider + ?Sized,
{
    find_by_walk_within(provider, path, pattern, FIND_WALK_BUDGET).await
}

pub(crate) async fn find_by_walk_within<P>(
    provider: &mut P,
    path: &str,
    pattern: &str,
    budget: std::time::Duration,
) -> Result<Vec<RemoteEntry>, ProviderError>
where
    P: StorageProvider + ?Sized,
{
    // A listing may answer from what it kept: without a session that would read
    // as a search that found nothing.
    if !provider.is_connected() {
        return Err(ProviderError::NotConnected);
    }
    // Some providers move their current folder as they list: a search must not
    // leave a later relative upload or delete in the last folder it walked.
    let start = provider.pwd().await?;
    let found = walk_for_find(provider, path, pattern, &start, budget).await;
    if provider.pwd().await.ok().as_deref() != Some(start.as_str()) {
        provider.return_to_folder(&start).await?;
    }
    found
}

async fn walk_for_find<P>(
    provider: &mut P,
    path: &str,
    pattern: &str,
    start: &str,
    budget: std::time::Duration,
) -> Result<Vec<RemoteEntry>, ProviderError>
where
    P: StorageProvider + ?Sized,
{
    let root = search_root(start, path);
    let mut walk = crate::sync_core::FindWalk::new(&root);
    let mut folders = vec![root.clone()];
    let mut listed = 0;
    let mut results = Vec::new();
    let started = std::time::Instant::now();
    while let Some(folder) = folders.pop() {
        listed += 1;
        if listed > FIND_FOLDER_LIMIT {
            return Err(ProviderError::Other(format!(
                "Search stopped after {FIND_FOLDER_LIMIT} folders under {root}: search a smaller folder"
            )));
        }
        if started.elapsed() >= budget {
            return Err(ProviderError::Other(format!(
                "Search stopped after {} s under {root}: search a smaller folder",
                budget.as_secs()
            )));
        }
        let entries = match provider.list(&folder).await {
            Ok(entries) => entries,
            Err(error) if folder == root || !listing_failure_is_the_folders(&error) => {
                return Err(error)
            }
            Err(error) => {
                tracing::warn!("find: skipping {folder:?}: {error}");
                continue;
            }
        };
        let sorted = walk.sort(&folder, entries);
        for (path, step) in &sorted.refused {
            tracing::warn!(
                "find: skipping {path:?}, named in {folder}: {}",
                step.reason()
            );
        }
        folders.extend(sorted.follow);
        for entry in sorted.entries {
            if matches_find_pattern(&entry.name, pattern) {
                results.push(entry);
                if results.len() >= FIND_RESULT_LIMIT {
                    return Ok(results);
                }
            }
        }
    }
    Ok(results)
}

/// The provider's own search, or a walk where it has none, never more than
/// [`FIND_RESULT_LIMIT`]: a caller reads that many as a search cut short.
pub(crate) async fn find_or_walk<P>(
    provider: &mut P,
    path: &str,
    pattern: &str,
) -> Result<Vec<RemoteEntry>, ProviderError>
where
    P: StorageProvider + ?Sized,
{
    let mut found = match provider.find(path, pattern).await {
        Err(ProviderError::NotSupported(_)) => find_by_walk(provider, path, pattern).await,
        found => found,
    }?;
    found.truncate(FIND_RESULT_LIMIT);
    Ok(found)
}

/// A local file's modification time in whole seconds, for a provider to keep on
/// an upload. Without it the server stamps the time of the upload, and a Compare
/// afterwards reads identical files as newer on that side (Requested 125).
pub(crate) fn local_modified(path: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::Timelike;
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    chrono::DateTime::<chrono::Utc>::from(modified).with_nanosecond(0)
}

/// [`local_modified`] as RFC 3339, the form Drive, OneDrive and Dropbox take.
pub(crate) fn local_modified_rfc3339(path: &str) -> Option<String> {
    local_modified(path).map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// H2: Maximum size for download_to_bytes operations (500 MB).
/// Prevents OOM when a remote file is unexpectedly large.
/// For larger files, use the streaming download() method instead.
pub const MAX_DOWNLOAD_TO_BYTES: u64 = 500 * 1024 * 1024;

/// The id of the row a version list gains when its API leaves the current
/// version out: the file as it is now. A provider that adds it downloads it
/// as the file and refuses to restore or delete it.
pub const CURRENT_VERSION_ID: &str = "current";

/// The cap on one answer a version listing reads (a page of versions, the
/// lookup of the file they belong to): download and restore read the listing
/// first, so an endless answer must end in an error, not in memory growth.
pub const VERSION_LISTING_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// The most pages a version listing follows: a server that keeps naming a
/// new page past it gets an error, never a history cut short.
pub const VERSION_LISTING_MAX_PAGES: usize = 200;

/// The most bytes a version listing reads over all its pages: each page is
/// capped at [`VERSION_LISTING_MAX_BYTES`], and the rows kept from every page
/// must not add up past this either.
pub const VERSION_LISTING_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// The error of a version listing still announcing pages at
/// [`VERSION_LISTING_MAX_PAGES`], or past [`VERSION_LISTING_MAX_TOTAL_BYTES`].
pub(crate) fn version_listing_too_long(path: &str) -> ProviderError {
    ProviderError::TransferFailed(format!(
        "The versions of {path} did not end within {VERSION_LISTING_MAX_PAGES} pages or {} MiB, \
         so none are shown: try again later",
        VERSION_LISTING_MAX_TOTAL_BYTES / (1024 * 1024)
    ))
}

/// The bytes a paged version listing has read so far, against
/// [`VERSION_LISTING_MAX_TOTAL_BYTES`]: each page is counted as it is read,
/// before its rows are kept.
#[derive(Default)]
pub(crate) struct VersionListingBudget {
    read: u64,
}

impl VersionListingBudget {
    /// Counts one page of `page_bytes`: an error once the pages read add up
    /// past the budget, never a history cut short.
    pub(crate) fn count(&mut self, page_bytes: usize, path: &str) -> Result<(), ProviderError> {
        self.read = self.read.saturating_add(page_bytes as u64);
        if self.read > VERSION_LISTING_MAX_TOTAL_BYTES {
            return Err(version_listing_too_long(path));
        }
        Ok(())
    }
}

/// A version listing answer as text, read up to [`VERSION_LISTING_MAX_BYTES`].
pub async fn version_listing_text(resp: reqwest::Response) -> Result<String, ProviderError> {
    version_listing_text_with(resp, |e| {
        http_send_error(e, |e| {
            ProviderError::TransferFailed(e.without_url().to_string())
        })
    })
    .await
}

/// [`version_listing_text`] with the provider's own mapping of a body that
/// broke off.
pub(crate) async fn version_listing_text_with(
    resp: reqwest::Response,
    body_error: impl FnOnce(reqwest::Error) -> ProviderError,
) -> Result<String, ProviderError> {
    let body = body_bytes_with_limit(resp, VERSION_LISTING_MAX_BYTES, body_error).await?;
    String::from_utf8(body)
        .map_err(|e| ProviderError::ParseError(format!("Version listing is not UTF-8: {e}")))
}

/// The next page URL a server named, accepted only on the origin of the API
/// the provider is configured for: same scheme, host and port, and no user
/// information. The caller sends its token or signature with the request
/// that follows, so an answer that names another origin (a tampered or
/// misbehaving server, a proxy that rewrites links) is refused before any
/// request: the token never leaves the configured API. `what` names the
/// listing in the error.
pub(crate) fn next_page_on_api_origin(
    api_base: &str,
    next: &str,
    what: &str,
) -> Result<String, ProviderError> {
    let refused = || {
        ProviderError::ServerError(format!(
            "{what}: the next page is outside the configured API, so it was not requested"
        ))
    };
    let base = reqwest::Url::parse(api_base).map_err(|_| refused())?;
    let url = reqwest::Url::parse(next).map_err(|_| refused())?;
    let same_origin = url.scheme() == base.scheme()
        && url.host_str() == base.host_str()
        && url.port_or_known_default() == base.port_or_known_default()
        && url.username().is_empty()
        && url.password().is_none();
    if same_origin {
        Ok(next.to_string())
    } else {
        Err(refused())
    }
}

/// Copy a fetched version over `to` the way every download writes it
/// ([`atomic_write::AtomicFile`]): by default beside it first, renamed over it
/// once whole, so a copy cut short (a full disk, a read error) leaves the
/// file already there untouched. With --inplace the user asked for writes in
/// place: the copy writes `to` directly, as every download then does.
pub(crate) async fn copy_version_into_place(
    from: &std::path::Path,
    to: &str,
) -> Result<(), ProviderError> {
    copy_version_into_place_in(from, to, atomic_write::inplace_active()).await
}

/// [`copy_version_into_place`] with the in-place mode given.
pub(crate) async fn copy_version_into_place_in(
    from: &std::path::Path,
    to: &str,
    inplace: bool,
) -> Result<(), ProviderError> {
    let mut source = tokio::fs::File::open(from)
        .await
        .map_err(ProviderError::IoError)?;
    let mut atomic = atomic_write::AtomicFile::new_in(to, inplace)
        .await
        .map_err(ProviderError::IoError)?;
    tokio::io::copy(&mut source, atomic.file_mut())
        .await
        .map_err(ProviderError::IoError)?;
    atomic.commit().await.map_err(ProviderError::IoError)
}

/// A request for a version's whole body is answered 200 only: a 206 or
/// another 2xx carries part of it, or none, even with a Content-Length that
/// matches what it sent. Checked after the provider's own refusal handling.
pub fn require_whole_version_body(
    resp: &reqwest::Response,
    what: &str,
) -> Result<(), ProviderError> {
    match resp.status() {
        reqwest::StatusCode::OK => Ok(()),
        status => Err(ProviderError::TransferFailed(format!(
            "{what}: the server answered HTTP {status}, not the whole version"
        ))),
    }
}

/// Write a version's whole body (checked by [`require_whole_version_body`])
/// to `local_path` the way a download does: through an
/// [`atomic_write::AtomicFile`], committed only once every byte the answer
/// announced has arrived.
pub async fn save_version_body(
    resp: reqwest::Response,
    local_path: &str,
    what: &str,
) -> Result<(), ProviderError> {
    stage_version_body(resp, local_path, what)
        .await?
        .commit()
        .await
        .map_err(ProviderError::IoError)
}

/// The id of the row on top bound to its file and to what the listing saw
/// of its contents: `{file}.{token}:current`, the token (a content tag, an
/// ETag, a size with a time) hex-encoded so it holds no separator. A
/// download of it reads the file only while it still shows that token,
/// before and after the body ([`bound_current_row_of`]), so a write between
/// the listing and the download, or during it, saves nothing.
pub(crate) fn bound_current_row(file_id: &str, token: &str) -> String {
    format!("{file_id}.{}:{CURRENT_VERSION_ID}", hex::encode(token))
}

/// The file id and the listed token of a row [`bound_current_row`] made;
/// None for any other id.
pub(crate) fn bound_current_row_of(version_id: &str) -> Option<(&str, String)> {
    let bound = version_id
        .strip_suffix(CURRENT_VERSION_ID)?
        .strip_suffix(':')?;
    let (file_id, token) = bound.rsplit_once('.')?;
    let token = String::from_utf8(hex::decode(token).ok()?).ok()?;
    (!file_id.is_empty()).then_some((file_id, token))
}

/// The refusal of a bound current row whose file no longer shows what its
/// listing saw: nothing was written.
pub(crate) fn current_row_changed(path: &str) -> ProviderError {
    ProviderError::NotFound(format!(
        "{path} is no longer the file whose versions were listed (it was written or replaced \
         since): nothing was saved, list its versions again"
    ))
}

/// [`stage_version_body`] staged whatever `--inplace` says: the body of a
/// bound current row is checked once it is read, and written in place,
/// bytes that are not the row's would already have replaced the destination.
pub async fn stage_bound_current_body(
    resp: reqwest::Response,
    local_path: &str,
    what: &str,
) -> Result<atomic_write::AtomicFile, ProviderError> {
    stage_version_body_in(resp, local_path, what, false).await
}

/// [`save_version_body`] up to the commit: the whole body written to the
/// staged file, which the caller commits once it has checked what the body
/// belongs to (dropped, it leaves the destination as it was, unless the user
/// asked for `--inplace`).
pub async fn stage_version_body(
    resp: reqwest::Response,
    local_path: &str,
    what: &str,
) -> Result<atomic_write::AtomicFile, ProviderError> {
    stage_version_body_in(resp, local_path, what, atomic_write::inplace_active()).await
}

async fn stage_version_body_in(
    resp: reqwest::Response,
    local_path: &str,
    what: &str,
    inplace: bool,
) -> Result<atomic_write::AtomicFile, ProviderError> {
    use futures_util::StreamExt;
    require_whole_version_body(&resp, what)?;
    let expected = resp.content_length();
    let mut stream = resp.bytes_stream();
    let mut atomic = atomic_write::AtomicFile::new_in(local_path, inplace)
        .await
        .map_err(ProviderError::IoError)?;
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|e| ProviderError::TransferFailed(format!("{what}: {}", e.without_url())))?;
        atomic
            .write_all(&chunk)
            .await
            .map_err(ProviderError::IoError)?;
        written += chunk.len() as u64;
    }
    if let Some(expected) = expected.filter(|expected| *expected != written) {
        return Err(ProviderError::TransferFailed(format!(
            "{what}: cut short, received {written} of {expected} bytes"
        )));
    }
    Ok(atomic)
}

/// The id a listed version carries where the provider names versions by a
/// label of the file (`1.0`, `2.0`): the file id with it, so an action sent
/// after another file took the path cannot reach that file's `2.0`.
pub fn bind_version_to_file(file_id: &str, label: &str) -> String {
    format!("{file_id}:{label}")
}

/// The label of a version id from [`bind_version_to_file`], refused when the
/// path now holds another file than the one it was listed from, or when the
/// id was not listed bound.
pub fn version_label_of_file<'a>(
    version_id: &'a str,
    file_id: &str,
    path: &str,
) -> Result<&'a str, ProviderError> {
    match version_id.split_once(':') {
        Some((listed, label)) if listed == file_id && !label.is_empty() => Ok(label),
        Some((listed, _)) => Err(ProviderError::NotFound(format!(
            "{path} is now another file (file id {file_id}, listed {listed}): \
             list its versions again"
        ))),
        None => Err(ProviderError::InvalidPath(format!(
            "{version_id} is not a version id listed for {path}: list its versions again"
        ))),
    }
}

/// Put a version list in the order every `list_versions` answers in, the one
/// the versions dialog reads (FileVersionsDialog.tsx labels row 0 Current and
/// offers no Restore on it): the current version first, then the others
/// newest first by `newest`.
///
/// `is_current` tells the current version by the file's own metadata (a
/// revision id, an mtime), never by its place in the API's answer, whose
/// order most APIs leave unspecified. When no row is current, `current` (the
/// file as it is now, or `None` for a file with no current state) becomes
/// row 0. With neither, the list is refused: the dialog would label the
/// newest past version Current by its place alone.
pub fn versions_current_first(
    versions: Vec<FileVersion>,
    is_current: impl Fn(&FileVersion) -> bool,
    current: impl FnOnce() -> Option<FileVersion>,
    newest: impl Fn(&FileVersion) -> i64,
) -> Result<Vec<FileVersion>, ProviderError> {
    let (mut head, mut rest): (Vec<_>, Vec<_>) = versions.into_iter().partition(|v| is_current(v));
    head.sort_by_key(|v| std::cmp::Reverse(newest(v)));
    let mut head = head.into_iter();
    let first = head.next().or_else(current);
    rest.extend(head);
    if first.is_none() && !rest.is_empty() {
        return Err(ProviderError::ServerError(CURRENT_VERSION_UNKNOWN.into()));
    }
    rest.sort_by_key(|v| std::cmp::Reverse(newest(v)));
    Ok(first.into_iter().chain(rest).collect())
}

/// Why a version list whose current version cannot be told is refused.
pub const CURRENT_VERSION_UNKNOWN: &str = "The server listed versions of this file without \
     saying which one is current, so none can be shown as current: list its versions again";

/// [`versions_current_first`] for an API whose current version is, by its
/// own definition, the latest one written (B2: a download by name serves the
/// most recent upload); `modified` is the server's upload time.
pub fn versions_latest_first(
    versions: Vec<FileVersion>,
) -> Result<Vec<FileVersion>, ProviderError> {
    let time = |v: &FileVersion| version_time_millis(v.modified.as_deref());
    let latest = versions.iter().map(time).max();
    versions_current_first(versions, |v| Some(time(v)) == latest, || None, time)
}

/// [`versions_current_first`] for an API that lists only the versions a
/// change replaced: the file as it is now becomes row 0, under
/// [`CURRENT_VERSION_ID`], and the listed ones follow newest first.
pub fn versions_after_the_file(
    mut versions: Vec<FileVersion>,
    file: &RemoteEntry,
) -> Vec<FileVersion> {
    versions.sort_by_key(|v| std::cmp::Reverse(version_time_millis(v.modified.as_deref())));
    std::iter::once(current_version_of(file))
        .chain(versions)
        .collect()
}

/// A local temp path a version passes through (a MEGAcmd download, a Drive
/// revision on its way back up), removed when the guard goes: after success,
/// on an error, and when the operation is dropped (Stop).
pub(crate) struct VersionTempFile(pub(crate) std::path::PathBuf);

impl VersionTempFile {
    /// A path under the temp folder that does not exist yet.
    pub(crate) fn new(prefix: &str) -> Self {
        Self(std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4())))
    }

    /// [`Self::new`], created empty and readable by its owner only (0600 on
    /// Unix) before any byte of the version is written to it.
    pub(crate) fn create_private(prefix: &str) -> std::io::Result<Self> {
        let temp = Self::new(prefix);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&temp.0)?;
        #[cfg(test)]
        LAST_PRIVATE_VERSION_TEMP.with(|last| *last.borrow_mut() = Some(temp.0.clone()));
        Ok(temp)
    }
}

// The last private version temp file made on this thread, so a test checks
// the cleanup of its own file and not a count of a directory that tests
// running in parallel share.
#[cfg(test)]
thread_local! {
    pub(crate) static LAST_PRIVATE_VERSION_TEMP: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

impl Drop for VersionTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Class guards over every provider's version code, read from the sources:
/// a provider added later meets them without a test of its own.
#[cfg(test)]
mod version_class_guards {
    /// The body of the first `fn <name>` in `source`, up to the next item of
    /// the same impl.
    fn body<'a>(source: &'a str, name: &str) -> &'a str {
        let start = source
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("no fn {name}"));
        let rest = &source[start..];
        let end = [
            "\n    async fn ",
            "\n    fn ",
            "\n    pub async fn ",
            "\n    pub fn ",
            "\n}\n",
        ]
        .iter()
        .filter_map(|next| rest[1..].find(next))
        .min()
        .unwrap_or(rest.len() - 1);
        &rest[..=end]
    }

    /// A version's whole body is accepted on 200 only (a 206 with a matching
    /// Content-Length is still a part): each `download_version` that reads
    /// the body itself checks it, in its own body or in the one helper named,
    /// by a call in its code (a comment naming a helper is no check).
    #[test]
    fn every_version_body_is_accepted_on_200_only() {
        const WHOLE: [&str; 5] = [
            "require_whole_version_body(",
            "save_version_body(",
            "stage_version_body(",
            "stage_bound_current_body(",
            "StatusCode::OK =>",
        ];
        for (file, source, reader) in [
            (
                "box_provider.rs",
                include_str!("box_provider.rs"),
                "download_version",
            ),
            ("b2.rs", include_str!("b2.rs"), "do_download_by_id"),
            ("dropbox.rs", include_str!("dropbox.rs"), "download_version"),
            ("koofr.rs", include_str!("koofr.rs"), "download_version"),
            ("kdrive.rs", include_str!("kdrive.rs"), "download_version"),
            (
                "zoho_workdrive.rs",
                include_str!("zoho_workdrive.rs"),
                "download_version",
            ),
            (
                "onedrive.rs",
                include_str!("onedrive.rs"),
                "download_version",
            ),
            (
                "google_drive.rs",
                include_str!("google_drive.rs"),
                "revision_response",
            ),
            ("s3.rs", include_str!("s3.rs"), "download_version"),
            (
                "webdav.rs",
                include_str!("webdav.rs"),
                "nextcloud_download_version",
            ),
        ] {
            let code: String = body(source, reader)
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                WHOLE.iter().any(|check| code.contains(check)),
                "{file}: {reader} accepts a version body without requiring 200"
            );
            assert!(
                !code.contains("tokio::fs::write(local_path"),
                "{file}: {reader} writes a version over the destination, not through AtomicFile"
            );
        }
    }

    /// No provider writes a download over the file it replaces: a write that
    /// fails half way would lose the file that was there. Every production
    /// line that creates or truncates a whole file by path is listed here with
    /// what it writes to, and a new one goes through
    /// [`atomic_write::write_whole`] or [`atomic_write::AtomicFile`].
    #[test]
    fn no_provider_writes_a_download_in_place() {
        const OWN_FILES: [(&str, &str, &str); 9] = [
            ("google_drive.rs", "restore_version", "its private temp"),
            ("mtp/backend.rs", "get_object", "the provider's partial"),
            (
                "mtp/windows_wpd.rs",
                "copy_stream_to_file",
                "the provider's partial",
            ),
            ("multi_thread.rs", "create_segmented_temp", "the temp"),
            ("multi_thread.rs", "temp_for_tests", "a temp, in tests only"),
            ("proton.rs", "stage_local_as_dest_in", "an upload's staging"),
            ("proton_native/client.rs", "client_uid_in", "a setting"),
            ("proton_native/provider.rs", "download", "its partial"),
            ("seen_local.rs", "create", "the file, with `--inplace`"),
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
        let mut folders = vec![root.clone()];
        let mut found = std::collections::BTreeSet::new();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                    continue;
                }
                let file = path.strip_prefix(&root).unwrap().to_string_lossy();
                let file = file.replace('\\', "/");
                if !file.ends_with(".rs")
                    || file.ends_with("_tests.rs")
                    || file == "atomic_write.rs"
                {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let (mut test_module, mut gated, mut function) = (false, false, "");
                for line in source.lines() {
                    if test_module {
                        // rustfmt closes a top-level module at the margin.
                        test_module = line != "}";
                        continue;
                    }
                    if line.starts_with("#[cfg(") && line.contains("test") {
                        gated = true;
                        continue;
                    }
                    if !line.is_empty() && !line.starts_with('#') {
                        test_module = gated && line.contains("mod ") && line.ends_with('{');
                        gated = false;
                    }
                    let code = line.trim_start();
                    if test_module || code.starts_with("//") {
                        continue;
                    }
                    if let Some((_, name)) = code.split_once("fn ") {
                        function = name.split(['(', '<']).next().unwrap_or(name);
                    }
                    if [
                        "fs::write(",
                        "File::create(",
                        "fs::copy(",
                        ".truncate(true)",
                    ]
                    .iter()
                    .any(|call| code.contains(call))
                    {
                        found.insert((file.clone(), function.to_string()));
                    }
                }
            }
        }
        let allowed: std::collections::BTreeSet<_> = OWN_FILES
            .iter()
            .map(|(file, function, _)| (file.to_string(), function.to_string()))
            .collect();
        assert_eq!(found, allowed, "a provider writes a whole file in place");
    }

    /// A restore is sent only after its version listing was read: only S3
    /// and B2 (list right apart from the copy right) may go on without it.
    #[test]
    fn only_s3_and_b2_restore_without_a_listing() {
        for (file, source) in [
            ("box_provider.rs", include_str!("box_provider.rs")),
            ("dropbox.rs", include_str!("dropbox.rs")),
            ("filelu.rs", include_str!("filelu.rs")),
            ("google_drive.rs", include_str!("google_drive.rs")),
            ("kdrive.rs", include_str!("kdrive.rs")),
            ("koofr.rs", include_str!("koofr.rs")),
            ("onedrive.rs", include_str!("onedrive.rs")),
            ("webdav.rs", include_str!("webdav.rs")),
            ("zoho_workdrive.rs", include_str!("zoho_workdrive.rs")),
        ] {
            assert!(
                !source.contains("refuse_a_restore_that_changes_nothing_when_listed"),
                "{file}: a restore goes on without its listing"
            );
            assert!(
                !source.contains("Err(_) => None"),
                "{file}: a failed listing is dropped before a restore"
            );
        }
    }

    /// A folder id cached before another client moved the folder answers
    /// the old folder: every version action of a provider that caches
    /// folder ids by path forgets the ones on the way to its file first, so
    /// it acts on the file at the path now or on nothing.
    #[test]
    fn every_version_action_walks_its_path_again() {
        for (file, source, marker) in [
            (
                "box_provider.rs",
                include_str!("box_provider.rs"),
                "forget_cached_ancestors",
            ),
            (
                "kdrive.rs",
                include_str!("kdrive.rs"),
                "forget_cached_ancestors",
            ),
            (
                "onedrive.rs",
                include_str!("onedrive.rs"),
                "forget_the_way_to",
            ),
        ] {
            for action in ["list_versions", "download_version", "restore_version"] {
                assert!(
                    body(source, action).contains(marker),
                    "{file}: {action} trusts a cached folder id"
                );
            }
        }
        let onedrive = body(include_str!("onedrive.rs"), "forget_the_way_to");
        for cache in ["remote_roots", "plain_folders"] {
            assert!(
                onedrive.contains(cache),
                "onedrive.rs keeps a cached {cache}"
            );
        }
    }

    /// Every operation, not only a version action, resolves through one
    /// function per provider, and none of them answers a cached id without
    /// the server confirming it: Box and kDrive confirm a walk that used the
    /// cache with one request on the folder found, Zoho walks every name
    /// (its API gives no path for an id in a documented shape), and
    /// OneDrive caches no id at all (a lookup by path is the one request a
    /// confirmation would cost) and reads each cached shortcut again.
    #[test]
    fn no_operation_acts_on_a_cached_id_the_server_did_not_confirm() {
        let boxp = include_str!("box_provider.rs");
        assert!(body(boxp, "resolve_folder_id").contains("self.folder_is_at("));
        let kdrive = include_str!("kdrive.rs");
        assert!(body(kdrive, "resolve_folder").contains("self.folder_is_at("));
        let zoho = body(
            include_str!("zoho_workdrive.rs"),
            "resolve_path_with_listing",
        );
        assert!(
            !zoho.contains("folder_cache.get(&"),
            "zoho_workdrive.rs resolves a name from the cache"
        );
        let onedrive = include_str!("onedrive.rs");
        assert!(!onedrive.contains("path_cache"), "onedrive.rs caches ids");
        for reader in ["get_item", "learn_parents"] {
            assert!(
                body(onedrive, reader).contains("self.confirm_cached_shortcuts("),
                "onedrive.rs {reader} trusts a cached shortcut"
            );
        }
    }

    #[test]
    fn only_the_path_and_the_folders_on_its_way_are_forgotten() {
        let mut cache: std::collections::HashMap<String, u8> = [
            "/",
            "",
            "/docs",
            "/Docs/Sub",
            "/docs/sub/a.txt",
            "/docs/subway",
            "/x",
            "docs",
        ]
        .into_iter()
        .map(|k| (k.to_string(), 0))
        .collect();
        super::forget_cached_ancestors(&mut cache, "/docs/sub/a.txt");
        let mut kept: Vec<&str> = cache.keys().map(String::as_str).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["", "/", "/docs/subway", "/x"]);
    }

    /// A version listing is a preflight of every download and restore, so
    /// none reads a body unbounded: each listing read, and each helper of
    /// one named here, goes through [`super::version_listing_text`] or
    /// [`super::response_bytes_with_limit`].
    #[test]
    fn every_version_listing_reads_a_bounded_body() {
        const UNBOUNDED: [&str; 4] = [".text()", ".json()", ".json::<", ".bytes()"];
        for (file, source, reader) in [
            ("b2.rs", include_str!("b2.rs"), "list_file_versions_page"),
            (
                "box_provider.rs",
                include_str!("box_provider.rs"),
                "list_versions",
            ),
            (
                "box_provider.rs",
                include_str!("box_provider.rs"),
                "file_entry_of_id",
            ),
            (
                "drime_cloud.rs",
                include_str!("drime_cloud.rs"),
                "drime_versions",
            ),
            ("dropbox.rs", include_str!("dropbox.rs"), "list_versions"),
            ("dropbox.rs", include_str!("dropbox.rs"), "version_metadata"),
            ("filelu.rs", include_str!("filelu.rs"), "parse_versions_api"),
            ("koofr.rs", include_str!("koofr.rs"), "version_file_info"),
            (
                "google_drive.rs",
                include_str!("google_drive.rs"),
                "list_versions",
            ),
            (
                "google_drive.rs",
                include_str!("google_drive.rs"),
                "head_revision",
            ),
            ("kdrive.rs", include_str!("kdrive.rs"), "list_versions"),
            ("kdrive.rs", include_str!("kdrive.rs"), "entry_of_file_id"),
            ("koofr.rs", include_str!("koofr.rs"), "list_versions"),
            ("onedrive.rs", include_str!("onedrive.rs"), "list_versions"),
            ("s3.rs", include_str!("s3.rs"), "list_versions"),
            (
                "webdav.rs",
                include_str!("webdav.rs"),
                "nextcloud_list_versions",
            ),
            ("webdav.rs", include_str!("webdav.rs"), "nextcloud_file_of"),
            (
                "webdav.rs",
                include_str!("webdav.rs"),
                "nextcloud_list_file_ids",
            ),
            (
                "zoho_workdrive.rs",
                include_str!("zoho_workdrive.rs"),
                "list_versions",
            ),
        ] {
            let code = body(source, reader);
            for read in UNBOUNDED {
                assert!(
                    !code.contains(read),
                    "{file}: {reader} reads a body with {read}, not bounded"
                );
            }
        }
    }
}

#[cfg(test)]
mod version_temp_file_tests {
    #[test]
    fn a_private_version_temp_file_is_owner_only_and_gone_on_drop() {
        let temp = super::VersionTempFile::create_private("aeroftp_temp_test").unwrap();
        let path = temp.0.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(path.exists());
        drop(temp);
        assert!(!path.exists());
    }
}

/// The row [`CURRENT_VERSION_ID`] a provider that lists only past versions
/// puts first: the file as it is now.
pub fn current_version_of(file: &RemoteEntry) -> FileVersion {
    FileVersion {
        id: CURRENT_VERSION_ID.to_string(),
        modified: file.modified.clone(),
        size: file.size,
        modified_by: None,
        deleted: false,
    }
}

/// Refuse to download or restore `version_id` of `path` when the list marks
/// it [`FileVersion::deleted`]: a delete or hide marker has no contents, and
/// the dialog hides both buttons on it, so the CLI and the agent tools get
/// the same answer from the backend.
///
/// A listing that fails decides nothing: reading one version by its id may
/// be allowed where listing them is not (S3 `s3:GetObjectVersion` without
/// `s3:ListBucketVersions`), and the server itself refuses a marker's id.
pub async fn refuse_a_deleted_version<P: StorageProvider + ?Sized>(
    provider: &mut P,
    path: &str,
    version_id: &str,
) -> Result<(), ProviderError> {
    let Ok(versions) = provider.list_versions(path).await else {
        return Ok(());
    };
    refuse_a_listed_marker(&versions, version_id)
}

/// What [`refuse_a_restore_that_changes_nothing`] listed before a restore,
/// for [`confirm_version_restored`]: the row of the version selected and the
/// row that was current then.
#[derive(Debug, Clone)]
pub struct RestorePreflight {
    pub selected: FileVersion,
    pub before: FileVersion,
    /// The id the server gave the version the restore made current (S3
    /// `x-amz-version-id`), when its answer names one: row 0 must then be it.
    pub made_current: Option<String>,
    /// Set by [`Self::bound_by_the_caller`].
    pub bound_by_the_caller: bool,
}

impl RestorePreflight {
    /// The preflight with the id the restore answer gave its new current
    /// version ([`Self::made_current`]); an empty one names nothing.
    pub fn made_current(mut self, id: Option<String>) -> Self {
        self.made_current = id.filter(|id| !id.trim().is_empty());
        self
    }

    /// The caller binds the restore itself after the check (Box reads the
    /// file's current version id back against the one its answer named):
    /// the check passing without a version named is then not the last word.
    pub fn bound_by_the_caller(mut self) -> Self {
        self.bound_by_the_caller = true;
        self
    }
}

/// Refuse to restore `version_id` of `path` when the restore cannot change
/// anything: a delete marker, as [`refuse_a_deleted_version`], or row 0 of
/// the list, the current version, which is the file itself (a restore of it
/// would only add a copy of the current contents on top, or be refused by
/// the server in its own words). A deleted file's row 0 is its deletion, so
/// its last contents below stay restorable. A listing that fails decides
/// nothing, as there; a listing that does not hold the id refuses it before
/// any call (the path now holds another file, or the id was mistyped), so
/// the listing must hold every version kept: each page of a paged one, and
/// a version a capped one leaves out read on its own (Dropbox). A bare
/// label (`1700000000`) is the listed row bound to a file with that label
/// (`42:1700000000`), as the providers that bind ids still accept one.
/// A listing that fails refuses the restore ([`restore_needs_its_listing`]):
/// without its rows the restore can be checked neither before nor after.
/// The rows listed come back, for [`confirm_version_restored`].
pub async fn refuse_a_restore_that_changes_nothing<P: StorageProvider + ?Sized>(
    provider: &mut P,
    path: &str,
    version_id: &str,
) -> Result<RestorePreflight, ProviderError> {
    let versions = provider
        .list_versions(path)
        .await
        .map_err(|e| restore_needs_its_listing(path, e))?;
    restore_preflight(&versions, path, version_id)
}

/// [`refuse_a_restore_that_changes_nothing`] for S3 and B2 only, where the
/// right to list versions is granted apart from the right to copy one, and
/// a key that may restore can be denied the listing: there a listing
/// denied (`PermissionDenied`) decides nothing (`None`), and the copy names
/// its target itself. Any other failure (a listing cut short, refused as
/// too long, malformed) refuses the restore like
/// [`refuse_a_restore_that_changes_nothing`].
pub async fn refuse_a_restore_that_changes_nothing_when_listed<P: StorageProvider + ?Sized>(
    provider: &mut P,
    path: &str,
    version_id: &str,
) -> Result<Option<RestorePreflight>, ProviderError> {
    match provider.list_versions(path).await {
        Ok(versions) => restore_preflight(&versions, path, version_id).map(Some),
        Err(ProviderError::PermissionDenied(_)) => Ok(None),
        Err(e) => Err(restore_needs_its_listing(path, e)),
    }
}

/// A purge of the version on top, refused before anything is sent: it is
/// the file itself, and deleting it is a deletion, not a purge of history
/// (the providers whose top row is `current` refuse it by that id already;
/// S3 and B2 name it by a native id). A delete marker on top stays
/// purgeable: that undeletes the file. The listing is read fresh, and a
/// purge goes on only when it shows the version is not the live one: a
/// listing denied (S3, B2 keys with delete but no list rights) cannot tell,
/// so it refuses the purge, as any other failure does.
pub async fn refuse_a_purge_of_the_live_version<P: StorageProvider + ?Sized>(
    provider: &mut P,
    path: &str,
    version_id: &str,
) -> Result<(), ProviderError> {
    let versions = match provider.list_versions(path).await {
        Ok(versions) => versions,
        Err(ProviderError::PermissionDenied(detail)) => {
            return Err(ProviderError::PermissionDenied(format!(
                "The versions of {path} cannot be listed with these credentials, so AeroFTP \
                 cannot tell the live version and nothing was purged: purge it with a key \
                 that may list versions ({detail})"
            )))
        }
        Err(e @ (ProviderError::NotFound(_) | ProviderError::NotConnected)) => return Err(e),
        Err(e) => {
            return Err(ProviderError::TransferFailed(format!(
                "The versions of {path} could not be listed ({e}), so nothing was purged: list \
                 its versions again"
            )))
        }
    };
    match versions.first() {
        Some(top) if listed_as(top, version_id) && !top.deleted => {
            Err(ProviderError::NotSupported(
                "This is the current version: it is the file itself, so nothing was purged".into(),
            ))
        }
        _ => Ok(()),
    }
}

/// Guard a version purge against deleting the live version (or doing so blind
/// when the version listing is denied) and then execute `delete_version`.
pub async fn purge_version_guarded<P: StorageProvider + ?Sized>(
    provider: &mut P,
    path: &str,
    version_id: &str,
) -> Result<(), ProviderError> {
    refuse_a_purge_of_the_live_version(provider, path, version_id).await?;
    provider.delete_version(path, version_id).await
}

/// The error of a restore whose version listing failed: a file gone or
/// replaced, a disconnect or a provider without versions keep their own
/// error; any other failure says no restore was sent.
pub(crate) fn restore_needs_its_listing(path: &str, error: ProviderError) -> ProviderError {
    match error {
        e @ (ProviderError::NotFound(_)
        | ProviderError::NotConnected
        | ProviderError::NotSupported(_)) => e,
        e => ProviderError::TransferFailed(format!(
            "The versions of {path} could not be listed ({e}), so no restore was sent: \
             list its versions again"
        )),
    }
}

/// [`refuse_a_restore_that_changes_nothing`] on the rows listed.
pub(crate) fn restore_preflight(
    versions: &[FileVersion],
    path: &str,
    version_id: &str,
) -> Result<RestorePreflight, ProviderError> {
    refuse_a_listed_marker(versions, version_id)?;
    let Some(selected) = versions.iter().find(|v| listed_as(v, version_id)).cloned() else {
        return Err(ProviderError::NotFound(format!(
            "Version {version_id} is not among the versions {path} lists now: list its \
             versions again"
        )));
    };
    let before = versions[0].clone();
    if before.id == selected.id && !before.deleted {
        return Err(ProviderError::NotSupported(
            "This is already the current version".into(),
        ));
    }
    Ok(RestorePreflight {
        selected,
        before,
        made_current: None,
        bound_by_the_caller: false,
    })
}

/// Whether `row` is the version `version_id` names: its own id, or, for a
/// bare label, the label of a row bound to a file ([`bind_version_to_file`]).
pub(crate) fn listed_as(row: &FileVersion, version_id: &str) -> bool {
    row.id == version_id
        || (!version_id.contains(':')
            && row
                .id
                .split_once(':')
                .is_some_and(|(_, label)| label == version_id))
}

/// The words every error opens with when the server took an operation but
/// its outcome could not be confirmed: the operation may already be done,
/// so nothing may send it again on its own (an auth-shaped text inside the
/// error, from the read that checks it, is no proof the server refused it).
pub const APPLIED_UNCONFIRMED: &str = "Applied, not confirmed:";

/// An error of an operation the server may already have applied
/// ([`APPLIED_UNCONFIRMED`]).
pub(crate) fn applied_unconfirmed(detail: String) -> ProviderError {
    ProviderError::TransferFailed(format!("{APPLIED_UNCONFIRMED} {detail}"))
}

/// The send error of a request that changes something and has no
/// precondition a second copy would fail: one that never connected sent
/// nothing; any other failure, a timeout included, may have come after the
/// server applied it, so it is [`applied_unconfirmed`] and never retried.
/// (`map_http_err` would make a timeout a plain [`ProviderError::Timeout`],
/// which callers retry.)
pub(crate) fn change_send_error(e: reqwest::Error, what: &str) -> ProviderError {
    if e.is_connect() {
        return ProviderError::ConnectionFailed(format!(
            "{what} was not sent: {}",
            e.without_url()
        ));
    }
    applied_unconfirmed(format!(
        "{what} was sent, but no answer came ({}): list its versions again before trying again",
        e.without_url()
    ))
}

/// The answer to a change that a gateway gave instead of the server (502,
/// 503, 504): the proxy in front gave up, which says nothing of whether the
/// server behind it applied the change, so it is [`applied_unconfirmed`].
/// `None` for any other status: a refusal the caller reports as its own.
pub(crate) fn gateway_left_unknown(
    status: reqwest::StatusCode,
    what: &str,
) -> Option<ProviderError> {
    matches!(status.as_u16(), 502..=504).then(|| {
        applied_unconfirmed(format!(
            "{what} was answered {status} by a gateway, which does not say whether it was \
             applied: list its versions again before trying again"
        ))
    })
}

/// [`change_send_error`] for a sender that has already mapped its error:
/// a timeout or any transport failure of a change with no precondition may
/// have come after the server applied it (a refused connect, which sent
/// nothing, cannot be told apart here and is taken as possibly applied
/// too: the caller is sent to list again, never to send twice).
pub(crate) fn sent_change_unconfirmed(e: ProviderError, what: &str) -> ProviderError {
    match e {
        ProviderError::Timeout
        | ProviderError::ConnectionLost(_)
        | ProviderError::ConnectionFailed(_)
        | ProviderError::NetworkError(_) => applied_unconfirmed(format!(
            "{what} was sent, but no answer came ({e}): list its versions again before trying \
             again"
        )),
        other => other,
    }
}

/// Whether `error` is one of [`applied_unconfirmed`]: never retried.
pub fn was_applied(error: &ProviderError) -> bool {
    matches!(error, ProviderError::TransferFailed(m) if m.starts_with(APPLIED_UNCONFIRMED))
}

/// After a restore the server answered with success: the file's current
/// version, listed again, must hold what the selected one held, as far as a
/// listing tells (its size, and not a deletion), and must not be the row
/// that was current before, unchanged (same id, time and size: a restore
/// the server dropped, which a size alone cannot tell when both versions
/// have the same length). When the answer named the version it made current
/// ([`RestorePreflight::made_current`]), row 0 must be that one, so a write
/// of the same length by someone else meanwhile is not taken for the
/// restore. Most restore answers prove nothing (204, `{}`, an empty 201),
/// and a 200 can still carry a failure (S3 CopyObject). A preflight of
/// `None` (an S3 or B2 listing denied before the restore,
/// [`refuse_a_restore_that_changes_nothing_when_listed`]) decides nothing; a
/// listing that fails now does not confirm the restore.
pub async fn confirm_version_restored<P: StorageProvider + ?Sized>(
    provider: &mut P,
    path: &str,
    preflight: Option<&RestorePreflight>,
) -> Result<(), ProviderError> {
    let Some(preflight) = preflight else {
        return Ok(());
    };
    let versions = provider.list_versions(path).await;
    restore_confirmed(versions, path, preflight)
}

/// [`confirm_version_restored`] on the listing read after the restore.
pub(crate) fn restore_confirmed(
    versions: Result<Vec<FileVersion>, ProviderError>,
    path: &str,
    preflight: &RestorePreflight,
) -> Result<(), ProviderError> {
    let selected = &preflight.selected;
    let not_restored = |held: String| {
        applied_unconfirmed(format!(
            "the server answered the restore of {path}, but its current version {held}, not \
             the {} bytes of the restored one: list its versions again",
            selected.size
        ))
    };
    let versions = versions.map_err(|e| not_restored(format!("could not be read ({e})")))?;
    let Some(current) = versions.first() else {
        return Err(not_restored("is not listed".into()));
    };
    if current.deleted {
        return Err(not_restored("is a deletion".into()));
    }
    if current.size != selected.size {
        return Err(not_restored(format!("holds {} bytes", current.size)));
    }
    if let Some(made) = &preflight.made_current {
        // Neither id is shown: the one the restore made comes from a header
        // of the answer (S3's `x-amz-version-id`), server text like any other.
        if &current.id != made {
            return Err(not_restored(
                "is another version than the one the restore made".to_string(),
            ));
        }
        return Ok(());
    }
    // Ids bound to a file (`<file>:<label>`, every row of the listing before)
    // must name that file on top after the restore too: another file the
    // path names now is no restore of the one listed, whatever its size, and
    // neither is a row bound to no file, which cannot be shown to be it.
    let file_of = |id: &str| id.split_once(':').map(|(file, _)| file.to_string());
    if let Some(listed) =
        file_of(&preflight.before.id).filter(|f| file_of(&selected.id).as_ref() == Some(f))
    {
        match file_of(&current.id) {
            Some(now) if now == listed => {}
            Some(now) => {
                return Err(not_restored(format!(
                    "is a version of another file ({now}, not {listed})"
                )))
            }
            None => {
                return Err(not_restored(format!(
                    "is {}, bound to no file, so it cannot be shown to be one of {listed}",
                    current.id
                )))
            }
        }
    }
    let before = &preflight.before;
    if current.id == before.id
        && current.modified == before.modified
        && current.size == before.size
        && current.deleted == before.deleted
    {
        return Err(not_restored(
            "is still the one it was before the restore".into(),
        ));
    }
    // The listing holds the size of the restored version and a row that
    // changed, but neither a version id the restore named nor a content
    // hash: a write of the same size by someone else, before or after the
    // answer, passes as well. The restore was sent, and it is not confirmed.
    if !preflight.bound_by_the_caller {
        return Err(applied_unconfirmed(format!(
            "the restore of {path} was sent and its current version now has the size of the \
             restored one, but the server names no version and lists no content hash, so it \
             could not be confirmed: list its versions again before restoring again"
        )));
    }
    Ok(())
}

fn refuse_a_listed_marker(versions: &[FileVersion], version_id: &str) -> Result<(), ProviderError> {
    // The same matching as the selection: a bare label names its row too.
    if versions
        .iter()
        .any(|v| listed_as(v, version_id) && v.deleted)
    {
        return Err(ProviderError::NotSupported(
            "This version is a delete marker: the file was deleted then and it has no \
             contents. Restore the version below it."
                .to_string(),
        ));
    }
    Ok(())
}

/// Milliseconds since the epoch of a provider version time, for
/// [`versions_current_first`]'s `newest`; 0 when it reads none. Read by the
/// single parser [`crate::parse_remote_mtime_millis`], which keeps the
/// fraction (two B2 uploads in one second stay apart).
pub fn version_time_millis(modified: Option<&str>) -> i64 {
    modified
        .and_then(crate::parse_remote_mtime_millis)
        .unwrap_or(0)
}

#[cfg(test)]
mod versions_order_tests {
    use super::*;

    fn sized(id: &str, size: u64, modified: &str) -> FileVersion {
        FileVersion {
            id: id.to_string(),
            modified: Some(modified.to_string()),
            size,
            modified_by: None,
            deleted: false,
        }
    }

    #[test]
    fn a_version_the_listing_does_not_hold_is_refused_and_a_bare_label_is_its_bound_row() {
        let listed = vec![
            sized("12:current", 4, "2026-11-18T10:00:00Z"),
            sized("12:2", 4, "2026-11-17T10:00:00Z"),
        ];
        assert!(matches!(
            restore_preflight(&listed, "/a.txt", "11:2"),
            Err(ProviderError::NotFound(_))
        ));
        let bare = restore_preflight(&listed, "/a.txt", "2").unwrap();
        assert_eq!(bare.selected.id, "12:2");
        assert_eq!(bare.before.id, "12:current");
        assert!(matches!(
            restore_preflight(&listed, "/a.txt", "current"),
            Err(ProviderError::NotSupported(_))
        ));
    }

    #[test]
    fn a_same_size_restore_is_confirmed_only_when_the_current_row_changed() {
        let listed = vec![
            sized("7:current", 4, "2026-11-18T10:00:00Z"),
            sized("7:2", 4, "2026-11-17T10:00:00Z"),
        ];
        let preflight = restore_preflight(&listed, "/a.txt", "7:2").unwrap();
        let unchanged = restore_confirmed(Ok(listed.clone()), "/a.txt", &preflight);
        assert!(matches!(unchanged, Err(ProviderError::TransferFailed(_))));
        let mut restored = listed.clone();
        restored[0].modified = Some("2026-11-18T10:05:00Z".into());
        assert!(sent_not_confirmed(&restore_confirmed(
            Ok(restored.clone()),
            "/a.txt",
            &preflight
        )));
        let bound = preflight.bound_by_the_caller();
        assert!(restore_confirmed(Ok(restored), "/a.txt", &bound).is_ok());
    }

    /// The restore was sent, its checks passed, and nothing binds it: a
    /// sent, not confirmed outcome, never retried.
    fn sent_not_confirmed(outcome: &Result<(), ProviderError>) -> bool {
        matches!(outcome, Err(e) if was_applied(e) && e.to_string().contains("could not be confirmed"))
    }

    /// Restoring F:2 (4 bytes) did not take effect, and another client wrote
    /// four other bytes as F:4: the row on top changed, has the size and
    /// names the same file, so every listing check passes. Without a version
    /// the restore named, that is not a confirmation: sent, not confirmed.
    /// The control: the restore named F:5, and F:5 on top confirms it while
    /// F:4 on top refuses it.
    #[test]
    fn an_unrelated_write_of_the_same_size_does_not_confirm_a_restore() {
        let listed = vec![
            sized("F:3", 4, "2026-11-18T10:00:00Z"),
            sized("F:2", 4, "2026-11-17T10:00:00Z"),
        ];
        let preflight = restore_preflight(&listed, "/f.txt", "F:2").unwrap();
        let mut foreign = listed.clone();
        foreign.insert(0, sized("F:4", 4, "2026-11-18T10:05:00Z"));
        assert!(sent_not_confirmed(&restore_confirmed(
            Ok(foreign.clone()),
            "/f.txt",
            &preflight
        )));
        let named = preflight.made_current(Some("F:5".into()));
        assert!(restore_confirmed(Ok(foreign), "/f.txt", &named).is_err());
        let mut restored = listed.clone();
        restored.insert(0, sized("F:5", 4, "2026-11-18T10:05:00Z"));
        assert!(restore_confirmed(Ok(restored), "/f.txt", &named).is_ok());
    }

    /// A delete marker is refused by the same matching that selects a row: by
    /// its bare label as by its bound id, while a bare label of a content row
    /// still selects that row.
    #[test]
    fn a_marker_is_refused_by_its_bare_label_as_by_its_bound_id() {
        let mut marker = sized("42:v1", 0, "2026-11-17T10:00:00Z");
        marker.deleted = true;
        let listed = vec![
            sized("42:v3", 4, "2026-11-18T10:00:00Z"),
            sized("42:v2", 4, "2026-11-17T12:00:00Z"),
            marker,
        ];
        for id in ["v1", "42:v1"] {
            assert!(
                matches!(
                    restore_preflight(&listed, "/a.txt", id),
                    Err(ProviderError::NotSupported(ref m)) if m.contains("delete marker")
                ),
                "{id}"
            );
        }
        assert_eq!(
            restore_preflight(&listed, "/a.txt", "v2")
                .unwrap()
                .selected
                .id,
            "42:v2"
        );
    }

    /// OneDrive F1 restored, and F2 put at the path before the check with a
    /// head of the same size: F2 is not F1's restore.
    #[test]
    fn a_restore_is_not_confirmed_by_another_file_at_the_path() {
        let listed = vec![
            sized("F1:3.0", 4, "2026-11-18T10:00:00Z"),
            sized("F1:2.0", 4, "2026-11-17T10:00:00Z"),
        ];
        let preflight = restore_preflight(&listed, "/f.txt", "F1:2.0").unwrap();
        let replaced = vec![sized("F2:1.0", 4, "2026-11-18T10:05:00Z")];
        let outcome = restore_confirmed(Ok(replaced), "/f.txt", &preflight);
        assert!(
            matches!(&outcome, Err(ProviderError::TransferFailed(m)) if m.contains("another file")),
            "{outcome:?}"
        );
        let restored = vec![
            sized("F1:4.0", 4, "2026-11-18T10:05:00Z"),
            sized("F1:3.0", 4, "2026-11-18T10:00:00Z"),
        ];
        assert!(sent_not_confirmed(&restore_confirmed(
            Ok(restored),
            "/f.txt",
            &preflight
        )));
    }

    /// Rows listed bound to file 42: a head bound to no file (`current`, `9`)
    /// cannot be shown to be 42's restore, and a head of file 43 (its
    /// `current`, same size, a new time) is another file's, both refused.
    #[test]
    fn a_restore_listed_bound_is_not_confirmed_by_an_unbound_or_foreign_head() {
        let listed = vec![
            sized("42:current", 4, "2026-11-18T10:00:00Z"),
            sized("42:1700000000", 4, "2026-11-17T10:00:00Z"),
        ];
        let preflight = restore_preflight(&listed, "/a.txt", "42:1700000000").unwrap();
        for head in ["current", "9", "43:current"] {
            let after = vec![sized(head, 4, "2026-11-18T10:05:00Z")];
            assert!(
                matches!(
                    restore_confirmed(Ok(after), "/a.txt", &preflight),
                    Err(ProviderError::TransferFailed(_))
                ),
                "{head}"
            );
        }
        let after = vec![sized("42:current", 4, "2026-11-18T10:05:00Z")];
        assert!(sent_not_confirmed(&restore_confirmed(
            Ok(after),
            "/a.txt",
            &preflight
        )));
    }

    #[test]
    fn a_restore_that_names_its_new_version_is_confirmed_only_by_that_version_on_top() {
        let listed = vec![
            sized("v2", 4, "2026-11-18T10:00:00Z"),
            sized("v1", 4, "2026-11-17T10:00:00Z"),
        ];
        let preflight = restore_preflight(&listed, "/a.txt", "v1")
            .unwrap()
            .made_current(Some("v3".into()));
        let mut foreign = listed.clone();
        foreign.insert(0, sized("v9", 4, "2026-11-18T10:05:00Z"));
        assert!(restore_confirmed(Ok(foreign), "/a.txt", &preflight).is_err());
        let mut restored = listed.clone();
        restored.insert(0, sized("v3", 4, "2026-11-18T10:05:00Z"));
        assert!(restore_confirmed(Ok(restored), "/a.txt", &preflight).is_ok());
        let failed = Err(ProviderError::NetworkError("cut".into()));
        assert!(restore_confirmed(failed, "/a.txt", &preflight).is_err());
    }

    fn row(id: &str, secs: i64) -> FileVersion {
        FileVersion {
            id: id.to_string(),
            modified: chrono::DateTime::from_timestamp(secs, 0).map(|t| t.to_rfc3339()),
            size: secs as u64,
            modified_by: None,
            deleted: false,
        }
    }

    fn ids(versions: &[FileVersion]) -> Vec<&str> {
        versions.iter().map(|v| v.id.as_str()).collect()
    }

    fn newest(v: &FileVersion) -> i64 {
        version_time_millis(v.modified.as_deref())
    }

    #[test]
    fn the_current_version_is_told_by_metadata_not_by_its_place() {
        let listed = vec![row("old", 10), row("head", 30), row("mid", 20)];
        let ordered = versions_current_first(listed, |v| v.id == "head", || None, newest).unwrap();
        assert_eq!(ids(&ordered), ["head", "mid", "old"]);
    }

    /// No row is current and the file's own state is unknown: the newest past
    /// version would be labelled Current by its place. The list is refused;
    /// an empty one stays empty.
    #[test]
    fn a_list_whose_current_version_is_unknown_is_refused() {
        let listed = vec![row("v1", 10), row("v2", 20)];
        let refused = versions_current_first(listed, |_| false, || None, newest);
        assert!(
            matches!(&refused, Err(ProviderError::ServerError(m)) if m == CURRENT_VERSION_UNKNOWN),
            "{refused:?}"
        );
        let empty = versions_current_first(Vec::new(), |_| false, || None, newest).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn a_list_without_the_current_version_gains_the_file_as_row_zero() {
        let listed = vec![row("v1", 10), row("v2", 20)];
        let ordered = versions_current_first(
            listed,
            |_| false,
            || Some(row(CURRENT_VERSION_ID, 40)),
            newest,
        )
        .unwrap();
        assert_eq!(ids(&ordered), [CURRENT_VERSION_ID, "v2", "v1"]);
    }

    #[test]
    fn the_current_row_is_built_only_when_no_listed_row_is_current() {
        let listed = vec![row("v1", 10), row("head", 20)];
        let ordered = versions_current_first(
            listed,
            |v| v.id == "head",
            || panic!("the listed current row is enough"),
            newest,
        )
        .unwrap();
        assert_eq!(ids(&ordered), ["head", "v1"]);
    }

    #[test]
    fn a_list_holding_the_current_version_puts_the_latest_first() {
        let listed = vec![row("v1", 10), row("v3", 30), row("v2", 20)];
        assert_eq!(
            ids(&versions_latest_first(listed).unwrap()),
            ["v3", "v2", "v1"]
        );
    }

    #[test]
    fn a_list_of_past_versions_gains_the_file_as_row_zero() {
        let file = RemoteEntry {
            name: "v.txt".into(),
            path: "/v.txt".into(),
            is_dir: false,
            size: 16,
            modified: Some("2026-11-16T15:02:00Z".into()),
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: Default::default(),
        };
        let ordered = versions_after_the_file(vec![row("v1", 10), row("v2", 20)], &file);
        assert_eq!(ids(&ordered), [CURRENT_VERSION_ID, "v2", "v1"]);
        assert_eq!(ordered[0].size, 16);
    }

    #[test]
    fn the_latest_of_two_uploads_in_one_second_comes_first() {
        let at = |id: &str, time: &str| FileVersion {
            modified: Some(time.to_string()),
            ..row(id, 0)
        };
        let listed = vec![
            at("older", "2026-11-16T19:54:44.100+00:00"),
            at("newer", "2026-11-16T19:54:44.900+00:00"),
        ];
        assert_eq!(
            ids(&versions_latest_first(listed).unwrap()),
            ["newer", "older"]
        );
    }

    #[test]
    fn version_times_read_rfc3339_and_http_dates() {
        assert_eq!(
            version_time_millis(Some("2023-11-14T22:13:20Z")),
            1_700_000_000_000
        );
        assert_eq!(
            version_time_millis(Some("2023-11-14T22:13:20.250Z")),
            1_700_000_000_250
        );
        assert_eq!(
            version_time_millis(Some("Tue, 14 Nov 2023 22:13:20 GMT")),
            1_700_000_000_000
        );
        assert_eq!(version_time_millis(Some("16Nov2026 15:53:00")), 0);
        assert_eq!(version_time_millis(None), 0);
    }
}

/// Defense-in-depth helper for the rare case where a server hands the full
/// `Content-Length` body to the TLS layer and *then* closes the connection
/// without sending a `close_notify` alert.
///
/// rustls (and Go `crypto/tls`, and schannel) report this as
/// `io::ErrorKind::UnexpectedEof` on the read that follows the body, while
/// permissive backends (OpenSSL with the default `SSL_OP_IGNORE_UNEXPECTED_EOF`)
/// silently accept what they got. This helper lets us match the permissive
/// behavior **only** when the count matches: no truncation-attack risk.
///
/// **Known case where this helper does NOT help**: the Filen Desktop WebDAV
/// bridge on Windows tears down the TLS connection so early that rustls
/// drops the body bytes before they reach the streaming reader, so `received`
/// stays at 0 and the helper returns false. That bug is server-side,
/// reproduces identically on rclone (Go) and curl (schannel), and is tracked
/// upstream at FilenCloudDienste/filen-desktop. See report 006 of the
/// 2026-05-09 Windows debug session for the full diagnostic trace.
///
/// Returns true only when ALL of:
/// 1. the response advertised a Content-Length (`expected > 0`)
/// 2. the streamed bytes already meet or exceed it (`received >= expected`)
/// 3. the reqwest error is classified as body/decode
/// 4. the underlying io::Error in the cause chain is `UnexpectedEof`
pub fn is_unexpected_eof_after_full_body(e: &reqwest::Error, received: u64, expected: u64) -> bool {
    use std::error::Error as _;
    if expected == 0 || received < expected {
        return false;
    }
    if !e.is_body() && !e.is_decode() {
        return false;
    }
    let mut src: Option<&(dyn std::error::Error + 'static)> = e.source();
    while let Some(s) = src {
        if let Some(io_err) = s.downcast_ref::<std::io::Error>() {
            if io_err.kind() == std::io::ErrorKind::UnexpectedEof {
                return true;
            }
        }
        src = s.source();
    }
    false
}

/// Classify a failed HTTP request the same way in every provider: a request
/// that got no reply inside the client's limits (the connect timeout, or the
/// read timeout while it waited for the answer) is [`ProviderError::Timeout`],
/// whatever the call site calls its other failures. Everything else goes to
/// `otherwise`, which keeps the call site's own variant and wording.
///
/// The call sites map on the text, and reqwest's `Display` for a timeout is
/// the generic "error sending request for url (...)": the timeout is only in
/// the source chain. Measured against a listener that accepts and never
/// writes, `aeroftp-cli stat` on WebDAV waited the 1800 s read timeout and
/// then exited 1, "Connection failed ... verify the service is running",
/// instead of 8, the exit code the CLI documents for a timeout.
pub fn http_send_error(
    e: reqwest::Error,
    otherwise: impl FnOnce(reqwest::Error) -> ProviderError,
) -> ProviderError {
    if e.is_timeout() {
        ProviderError::Timeout
    } else {
        otherwise(e)
    }
}

/// A JSON parse error of a server reply as its category and position only,
/// never its text: serde's message quotes the value it rejected, and a reply
/// can echo the request (a URL with its `key=`, a token) in a field of the
/// wrong type.
pub(crate) fn json_parse_error(e: &serde_json::Error) -> String {
    format!(
        "{:?} at line {}, column {}",
        e.classify(),
        e.line(),
        e.column()
    )
}

/// [`json_parse_error`] of the serde error behind a reqwest decode error,
/// if there is one. reqwest's own text for it ("error decoding response
/// body") quotes nothing; this is for a caller that would show the cause.
pub(crate) fn json_decode_error(e: &reqwest::Error) -> Option<String> {
    let mut source = std::error::Error::source(e);
    while let Some(inner) = source {
        if let Some(parse) = inner.downcast_ref::<serde_json::Error>() {
            return Some(json_parse_error(parse));
        }
        source = inner.source();
    }
    None
}

/// [`http_send_error`] as a `map_err` for a reqwest result, which is how the
/// HTTP providers map their requests: `.map_http_err(|e| ...)` in place of
/// `.map_err(|e| ...)`, with the same closure for every failure that is not
/// a timeout. It exists only for `reqwest::Error`, so it cannot land on a
/// result whose error says nothing about a timeout.
pub trait HttpResultExt<T> {
    fn map_http_err(
        self,
        otherwise: impl FnOnce(reqwest::Error) -> ProviderError,
    ) -> Result<T, ProviderError>;
}

impl<T> HttpResultExt<T> for Result<T, reqwest::Error> {
    fn map_http_err(
        self,
        otherwise: impl FnOnce(reqwest::Error) -> ProviderError,
    ) -> Result<T, ProviderError> {
        self.map_err(|e| http_send_error(e, otherwise))
    }
}

/// The rule of [`http_send_error`] one level up: a caller that wraps an error
/// its own request already classified (a connect that files every failure of
/// a step as "authentication failed", a step that adds its own context)
/// passes a [`ProviderError::Timeout`] through as it is, so the retry, the
/// exit code and the session handling still see a timeout. Every other error
/// goes to `otherwise`.
///
/// Not for a step that leaves an operation half done (the second rename of a
/// move, the delete after a copy): there the error describes where things
/// are now, and a timeout read as "retry" would repeat the first half.
pub fn keep_timeout(
    e: ProviderError,
    otherwise: impl FnOnce(ProviderError) -> ProviderError,
) -> ProviderError {
    match e {
        ProviderError::Timeout => e,
        other => otherwise(other),
    }
}

/// A whole-object hash must consume exactly the size pinned before its read.
/// A self-consistent HTTP200 Content-Length can still describe only part of
/// the object; it is not a substitute for the caller's known object size.
pub fn validate_hash_length(path: &str, expected: u64, actual: u64) -> Result<(), ProviderError> {
    if actual != expected {
        return Err(ProviderError::TransferFailed(format!(
            "{path}: expected {expected} bytes for hashing, downloaded {actual}"
        )));
    }
    Ok(())
}

/// H2: Read a reqwest Response into Vec<u8> with a size cap.
/// Checks Content-Length first; if absent, reads up to `limit` bytes via streaming.
///
/// Tolerates a missing TLS close_notify when the full Content-Length has
/// already been received (see [`is_unexpected_eof_after_full_body`]).
pub async fn response_bytes_with_limit(
    resp: reqwest::Response,
    limit: u64,
) -> Result<Vec<u8>, ProviderError> {
    body_bytes_with_limit(resp, limit, |e| {
        http_send_error(e, |e| {
            ProviderError::TransferFailed(e.without_url().to_string())
        })
    })
    .await
}

/// The window of a ranged read (`offset`, `len` bytes, `len > 0`, its end
/// checked not to wrap by the caller), read from its answer with a bound
/// set by the window, not by the object: a 206 must name exactly the window
/// and is refused at the first byte past it, and a 200 (the range ignored,
/// the whole object sent) is read only up to the window's end, the bytes
/// before it dropped as they arrive and the rest never read. `what` names
/// the read in a refusal ([`multi_thread::parallel_refused`]).
pub(crate) async fn ranged_read_window(
    mut resp: reqwest::Response,
    offset: u64,
    len: u64,
    what: &str,
    path: &str,
) -> Result<Vec<u8>, ProviderError> {
    let end = offset + (len - 1);
    let status = resp.status();
    let answered = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let refused = |why: String| {
        ProviderError::ParallelRefused(multi_thread::parallel_refused(what, path, &why))
    };
    // The header is checked before any byte is read, against the window.
    let answer = multi_thread::ranged_answer(status, answered.as_deref(), len, offset, end)
        .map_err(refused)?;
    let mut window: Vec<u8> = Vec::with_capacity(len.min(8 * 1024 * 1024) as usize);
    match answer {
        multi_thread::RangedAnswer::Window => {
            while let Some(chunk) = resp.chunk().await.map_err(multi_thread::range_read_error)? {
                if window.len() as u64 + chunk.len() as u64 > len {
                    return Err(refused(format!(
                        "the server said bytes {offset}-{end} and sent more than {len} bytes"
                    )));
                }
                window.extend_from_slice(&chunk);
            }
            if window.len() as u64 != len {
                return Err(refused(format!(
                    "the server said bytes {offset}-{end} and sent {} bytes instead of {len}",
                    window.len()
                )));
            }
        }
        multi_thread::RangedAnswer::WholeObject => {
            let mut read: u64 = 0;
            while (window.len() as u64) < len {
                let Some(chunk) = resp.chunk().await.map_err(multi_thread::range_read_error)?
                else {
                    break;
                };
                let chunk_start = read;
                read += chunk.len() as u64;
                if read <= offset {
                    continue;
                }
                let from = offset.saturating_sub(chunk_start) as usize;
                let wanted = (len - window.len() as u64) as usize;
                let take = wanted.min(chunk.len() - from);
                window.extend_from_slice(&chunk[from..from + take]);
            }
        }
    }
    Ok(window)
}

/// The reader behind [`response_bytes_with_limit`], with the mapping of a
/// failed body read left to the caller.
async fn body_bytes_with_limit(
    resp: reqwest::Response,
    limit: u64,
    body_error: impl FnOnce(reqwest::Error) -> ProviderError,
) -> Result<Vec<u8>, ProviderError> {
    // Check Content-Length header if present
    let expected = resp.content_length();
    if let Some(cl) = expected {
        if cl > limit {
            return Err(ProviderError::TransferFailed(format!(
                "File too large for in-memory download ({:.1} MB). Use streaming download for files over {:.0} MB.",
                cl as f64 / 1_048_576.0,
                limit as f64 / 1_048_576.0,
            )));
        }
    }
    let expected = expected.unwrap_or(0);

    // Stream the body with a size guard
    let mut bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    use futures_util::StreamExt;
    loop {
        match stream.next().await {
            Some(Ok(chunk)) => {
                if bytes.len() as u64 + chunk.len() as u64 > limit {
                    return Err(ProviderError::TransferFailed(format!(
                        "Download exceeded {:.0} MB size limit. Use streaming download for large files.",
                        limit as f64 / 1_048_576.0,
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(e)) => {
                if is_unexpected_eof_after_full_body(&e, bytes.len() as u64, expected) {
                    tracing::warn!(
                        "[HTTP] Server closed connection without TLS close_notify but full body received ({}/{} bytes); accepting",
                        bytes.len(),
                        expected
                    );
                    break;
                }
                return Err(body_error(e));
            }
            None => break,
        }
    }

    Ok(bytes)
}

/// F-011: Unescape the five standard XML entities in an error string.
/// S3, WebDAV, and Azure return XML error bodies, so a `<Message>` extracted
/// verbatim keeps `&apos;`/`&amp;`/`&lt;` etc. That is correct for an XML sink
/// but garbles a plain-text or JSON error field (an agent pattern-matching the
/// message sees `&apos;` instead of `'`). Plain-text/JSON error bodies never
/// contain these entity sequences, so unescaping them is a no-op there and a
/// fix for the XML providers. `&amp;` is decoded last so a double-escaped
/// `&amp;lt;` does not collapse in one pass.
pub(crate) fn unescape_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    // One pass over every reference, as XML decodes it: the five named
    // entities and any decimal or hexadecimal one, zero padded or not
    // (`&#034;`, `&#x0022;`). A list of spellings always missed one, and a
    // quote that stayed encoded let a credential scrub stop short.
    static REFERENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"&(?:#([0-9]+)|#[xX]([0-9A-Fa-f]+)|(lt|gt|quot|apos|amp));").unwrap()
    });
    REFERENCE
        .replace_all(s, |found: &regex::Captures| {
            // Any number of leading zeros; a value past the last code point
            // is no character and stays as written.
            let number = match (found.get(1), found.get(2)) {
                (Some(decimal), _) => decimal_or_hex(decimal.as_str(), 10),
                (_, Some(hex)) => decimal_or_hex(hex.as_str(), 16),
                _ => None,
            };
            let decoded = match (number, found.get(3).map(|name| name.as_str())) {
                (Some(code), _) => char::from_u32(code)
                    // A control character stays encoded: decoded, an escape
                    // sequence would reach a terminal through the CLI.
                    .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
                    .map(String::from),
                (None, Some("lt")) => Some("<".to_string()),
                (None, Some("gt")) => Some(">".to_string()),
                (None, Some("quot")) => Some("\"".to_string()),
                (None, Some("apos")) => Some("'".to_string()),
                (None, Some("amp")) => Some("&".to_string()),
                _ => None,
            };
            decoded.unwrap_or_else(|| found[0].to_string())
        })
        .into_owned()
}

/// The value of a reference's digits, leading zeros ignored; `None` past `u32`.
fn decimal_or_hex(digits: &str, radix: u32) -> Option<u32> {
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    u32::from_str_radix(significant, radix).ok()
}

/// The most layers of escaping `fully_unescaped` decodes.
pub(crate) const ESCAPE_LAYERS_DECODED: usize = 8;

/// `s` decoded until no reference is left, for text that is scrubbed for
/// credentials and then shown, or `None` when it is still decoding after
/// `ESCAPE_LAYERS_DECODED` passes. A server can escape a value twice
/// (`&amp;quot;`); scrubbing the once-decoded text would leave a quote
/// encoded and the value after it unmatched. Text escaped deeper than that is
/// not shown at all: a bound is needed (a reply of `&amp;amp;amp;...` peels
/// one layer a pass), and text cut off at it can still hide a separator.
pub(crate) fn fully_unescaped(s: &str) -> Option<String> {
    let mut text = s.to_string();
    for _ in 0..ESCAPE_LAYERS_DECODED {
        let next = unescape_xml_entities(&text);
        if next == text {
            return Some(text);
        }
        text = next;
    }
    (unescape_xml_entities(&text) == text).then_some(text)
}

/// `text` with every value a session sent a server replaced by
/// `[REDACTED]`, or `None` when it holds a value shorter than eight bytes.
/// A server can only reflect what it received, so a value is caught in any
/// syntax around it. A short value (a short profile password) cannot be cut
/// out of the word it touches, and replacing every occurrence would garble
/// ordinary words, so text that holds one is not shown at all.
pub(crate) fn without_sent_values(text: &str, sent: &[String]) -> Option<String> {
    let (long, short): (Vec<String>, Vec<String>) = sent
        .iter()
        .filter(|value| !value.is_empty())
        .cloned()
        .partition(|value| value.len() >= 8);
    if contains_any_spelling(text, &short) {
        return None;
    }
    Some(redact_values(text, &long, "[REDACTED]"))
}

/// What an error shows of a reply that holds a short value this session
/// sent: its size only.
pub(crate) fn reply_with_a_sent_value(bytes: usize) -> String {
    format!("a reply of {bytes} bytes, withheld: it contains a value this session sent")
}

/// A JSON reply as an error may show it, as `without_sent_values` does for
/// text. A reply that parses is read as its values, so an echo spelled with
/// JSON's optional escapes (`\/`, `a`) is the value again: a value sent
/// is cut out of each string, and a string (or key) holding a short one,
/// which cannot be cut out of the word it touches, is replaced whole, so
/// the rest of the reply (a reason code) is still shown. A reply that does
/// not parse is taken as text, with each value also looked for in the
/// escaped spelling JSON requires (a `"` in a password echoes as `\"`),
/// unless it holds a `\` once its entities are decoded, when it is not
/// shown. Entities are decoded first (`&#47;`), as the sanitizer that
/// follows would decode them; a string that still holds a `\` after that
/// (`&#92;u002f`) is replaced whole.
pub(crate) fn json_reply_without_sent_values(body: &str, sent: &[String]) -> Option<String> {
    let (long, short): (Vec<String>, Vec<String>) = sent
        .iter()
        .filter(|value| !value.is_empty())
        .cloned()
        .partition(|value| value.len() >= 8);
    if let Ok(mut reply) = serde_json::from_str::<serde_json::Value>(body) {
        scrub_sent_values(&mut reply, &long, &short);
        return serde_json::to_string(&reply).ok();
    }
    // Text that does not parse but holds an escape, once its entities are
    // decoded, may spell a value in any of JSON's ways (a reply cut short):
    // it is not shown.
    let decoded = fully_unescaped(body)?;
    if (!long.is_empty() || !short.is_empty()) && decoded.contains('\\') {
        return None;
    }
    let mut spellings: Vec<String> = sent.to_vec();
    spellings.extend(sent.iter().filter_map(|value| {
        let quoted = serde_json::to_string(value).ok()?;
        Some(quoted[1..quoted.len() - 1].to_string())
    }));
    // `sanitize_api_error` decodes entities after this: the scrub reads the
    // text already decoded, so `&#47;` cannot bring a value back.
    without_sent_values(&decoded, &spellings)
}

fn scrub_sent_values(value: &mut serde_json::Value, long: &[String], short: &[String]) {
    // Each string is read decoded (`&#47;` is `/`), as `sanitize_api_error`
    // will read it; one that does not settle goes whole.
    let any_sent = !long.is_empty() || !short.is_empty();
    let scrubbed = |text: &str| {
        let Some(text) = fully_unescaped(text) else {
            return "[REDACTED]".to_string();
        };
        // An escape left after the entities (`&#92;u002f` is `/`) can
        // spell a value no matcher reads.
        if (any_sent && text.contains('\\')) || contains_any_spelling(&text, short) {
            "[REDACTED]".to_string()
        } else {
            redact_values(&text, long, "[REDACTED]")
        }
    };
    match value {
        serde_json::Value::String(text) => *text = scrubbed(text),
        // A value sent can come back as a bare scalar (`true`, `42`). A
        // number is read as a float, so its spelling here is not the one
        // sent (`100000000000000000000` prints `1e20`): it is also compared
        // by value with every sent value that reads as a number.
        serde_json::Value::Number(_) | serde_json::Value::Bool(_) | serde_json::Value::Null => {
            let text = value.to_string();
            let equals_a_sent_number = value.as_f64().is_some_and(|number| {
                long.iter()
                    .chain(short)
                    .filter_map(|sent| sent.parse::<f64>().ok())
                    .any(|sent| sent == number)
            });
            if equals_a_sent_number || scrubbed(&text) != text {
                *value = serde_json::Value::String("[REDACTED]".to_string());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                scrub_sent_values(item, long, short);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, mut item) in std::mem::take(map) {
                scrub_sent_values(&mut item, long, short);
                map.insert(scrubbed(&key), item);
            }
        }
    }
}

/// `text` with each of `values` replaced by `placeholder`, in every spelling
/// a reflection can take: as given, percent-encoded, and decoded the way the
/// text was (`fully_unescaped`, so a value holding a literal `&amp;` matches
/// its decoded echo). A percent escape matches in either letter case (`%2F`,
/// `%2f`); everything else matches exactly. Longest spelling first.
pub(crate) fn redact_values(text: &str, values: &[String], placeholder: &str) -> String {
    match spellings_of(values) {
        Some(Ok(spellings)) => spellings
            .replace_all(text, regex::NoExpand(placeholder))
            .into_owned(),
        Some(Err(_)) => placeholder.to_string(),
        None => text.to_string(),
    }
}

/// The password and the secret `extra` values of a connection config, for
/// [`redact_secret_values`], and the API key a Telnyx profile can hold as its
/// user name. Does not include non-secret options.
pub(crate) fn config_secret_values(config: &ProviderConfig) -> Vec<String> {
    let endpoint = config
        .extra
        .get("endpoint")
        .filter(|e| !e.trim().is_empty());
    let key_as_name =
        s3_vendor_limits::S3VendorLimits::for_endpoint(Some(endpoint.unwrap_or(&config.host)))
            .access_key_is_secret
            .then(|| {
                crate::bridge_shared::telnyx_api_key(
                    config.username.as_deref().unwrap_or_default(),
                    config.password.as_deref(),
                )
                .map(|key| key.to_string())
            })
            .flatten();
    config
        .password
        .iter()
        .chain(
            config
                .extra
                .iter()
                .filter(|(key, _)| crate::ai_tools::is_secret_approval_key(key))
                .map(|(_, value)| value),
        )
        .cloned()
        .chain(key_as_name)
        .collect()
}

/// `text` without the credentials a pattern can find, and without each of
/// `secrets` of at least four characters, in its exact or percent-encoded
/// spelling. A shorter one can be in ordinary words, and marking them would show
/// it: a text that has it as a word of its own is not shown.
pub(crate) fn redact_secret_values(text: &str, secrets: &[String]) -> String {
    if holds_a_short_secret(text, secrets) {
        return withheld_error(text, SHORT_SECRET_IN_ERROR);
    }
    let values: zeroize::Zeroizing<Vec<String>> = zeroize::Zeroizing::new(
        secrets
            .iter()
            .filter(|value| value.chars().count() >= 4)
            .cloned()
            .collect(),
    );
    let known = |text: &str| match spellings_of(&values) {
        Some(Ok(spellings)) => spellings
            .find_iter(text)
            .map(|found| found.range())
            .collect(),
        // `redact_values` then shows nothing of the text.
        Some(Err(_)) | None => Vec::new(),
    };
    let labelled = crate::ai::sanitize_around(text, known);
    without_cut_secrets(&redact_values(&labelled, &values, "[REDACTED]"), &values)
}

/// `text` without the first characters of one of `secrets`, eight or more, right
/// before a `...`: [`sanitize_plain_error`] can have cut the text of a provider
/// inside it, and what is left is no longer the secret.
fn without_cut_secrets(text: &str, secrets: &[String]) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("...") {
        let before = &rest[..at];
        let held = |secret: &String| {
            let ends = secret.char_indices().skip(8).map(|(end, _)| end);
            ends.filter(|end| before.ends_with(&secret[..*end])).last()
        };
        match secrets.iter().filter_map(held).max() {
            Some(cut) => {
                clean.push_str(&before[..at - cut]);
                clean.push_str("[REDACTED]");
            }
            None => clean.push_str(before),
        }
        clean.push_str("...");
        rest = &rest[at + 3..];
    }
    clean.push_str(rest);
    clean
}

/// `reason` in place of `text`, which cannot be shown. A refused sign-in still says
/// that it is one: a caller, or `ai::safe_tool_error`, tells it apart.
fn withheld_error(text: &str, reason: &str) -> String {
    if crate::ai::sign_in_refused(text) {
        format!("Authentication failed: {reason}")
    } else {
        reason.to_string()
    }
}

/// Shown in place of the error of a connection whose secrets are not known.
const UNREAD_SECRETS_IN_ERROR: &str = "the error text is not shown because the saved credentials could not be read again to keep them out of it.";

/// [`redact_secret_values`] for the error of a connection. `None` when its
/// secrets could not be read: nobody can then tell whether the text has one.
pub(crate) fn redact_connection_secrets(text: &str, secrets: Option<&[String]>) -> String {
    match secrets {
        Some(secrets) => redact_secret_values(text, secrets),
        None => withheld_error(text, UNREAD_SECRETS_IN_ERROR),
    }
}

/// Shown in place of an error that has a short password in it.
const SHORT_SECRET_IN_ERROR: &str = "the error text is not shown because it may contain the saved password. Only one of 4 or more characters can be cut out of it.";

/// Whether one of `secrets` of fewer than four characters stands in `text` on its
/// own, in any spelling: inside a longer word nobody can tell it from the word.
fn holds_a_short_secret(text: &str, secrets: &[String]) -> bool {
    let short: zeroize::Zeroizing<Vec<String>> = zeroize::Zeroizing::new(
        secrets
            .iter()
            .filter(|value| value.chars().count() < 4)
            .cloned()
            .collect(),
    );
    let spellings = match spellings_of(&short) {
        Some(Ok(spellings)) => spellings,
        Some(Err(_)) => return true,
        None => return false,
    };
    let joined = |left: Option<char>, right: Option<char>| {
        left.is_some_and(char::is_alphanumeric) && right.is_some_and(char::is_alphanumeric)
    };
    let mut from = 0;
    while let Some(found) = spellings.find_at(text, from) {
        let word = found.as_str();
        let before = joined(
            text[..found.start()].chars().next_back(),
            word.chars().next(),
        );
        let after = joined(word.chars().next_back(), text[found.end()..].chars().next());
        if !before && !after {
            return true;
        }
        // The next one can begin inside this one.
        from = found.start() + word.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// The error of a connection as [`sanitize_api_error`] shows it, without the
/// `secrets` of the connection. They go from the whole text: cut to its first
/// line or to its length, it could end in half of one.
pub(crate) fn sanitize_connect_error(error: &str, secrets: &[String]) -> String {
    match fully_unescaped(error) {
        Some(decoded) => sanitize_plain_error(&redact_secret_values(&decoded, secrets)),
        None => deeply_escaped_reply(error.len()),
    }
}

/// Whether `text` holds any of `values` in any spelling `redact_values`
/// would remove. An unbuildable pattern counts as present, so a caller that
/// withholds on a match withholds.
pub(crate) fn contains_any_spelling(text: &str, values: &[String]) -> bool {
    match spellings_of(values) {
        Some(Ok(spellings)) => spellings.is_match(text),
        Some(Err(_)) => true,
        None => false,
    }
}

/// One regex for every spelling of `values`, longest first; `None` when
/// there is no value.
fn spellings_of(values: &[String]) -> Option<Result<regex::Regex, regex::Error>> {
    let mut forms: Vec<(usize, String)> = values
        .iter()
        .filter(|value| !value.is_empty())
        .flat_map(|value| {
            [
                Some((value.len(), mixed_spelling_pattern(value))),
                Some((value.len(), spelling_pattern(value))),
                Some(urlencoding::encode(value).into_owned())
                    .map(|form| (form.len(), spelling_pattern(&form))),
                fully_unescaped(value).map(|form| (form.len(), spelling_pattern(&form))),
            ]
            .into_iter()
            .flatten()
        })
        .collect();
    forms.sort_by_key(|(len, _)| std::cmp::Reverse(*len));
    let mut alternatives: Vec<String> = Vec::with_capacity(forms.len());
    for (_, pattern) in forms {
        if !alternatives.contains(&pattern) {
            alternatives.push(pattern);
        }
    }
    if alternatives.is_empty() {
        return None;
    }
    // Too large a pattern is an error: the callers then say nothing of the
    // text rather than risk it.
    Some(regex::Regex::new(&format!(
        "(?:{})",
        alternatives.join("|")
    )))
}

/// A regex matching `value` with any of its characters percent-encoded and the
/// others left as they are, in either letter case: a URL builder encodes some
/// characters of a path segment (`+`, `=`) and leaves others (`/`), so a value
/// holding both reaches the URL in a spelling that is neither the raw nor the
/// fully encoded one. Unreserved characters are never encoded, so they match
/// only as themselves.
fn mixed_spelling_pattern(value: &str) -> String {
    let mut pattern = String::new();
    for c in value.chars() {
        let mut utf8 = [0; 4];
        let literal = regex::escape(c.encode_utf8(&mut utf8));
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') {
            pattern.push_str(&literal);
        } else {
            let encoded: String = c
                .encode_utf8(&mut utf8)
                .bytes()
                .map(|byte| format!("%(?i:{byte:02X})"))
                .collect();
            pattern.push_str(&format!("(?:{literal}|{encoded})"));
        }
    }
    pattern
}

/// A regex matching `form` exactly, except that each `%XX` escape matches in
/// either letter case.
fn spelling_pattern(form: &str) -> String {
    let bytes = form.as_bytes();
    let mut pattern = String::new();
    let mut i = 0;
    while i < form.len() {
        if bytes[i] == b'%'
            && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
            && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            pattern.push_str(&format!("%(?i:{})", &form[i + 1..i + 3]));
            i += 3;
        } else {
            let c = form[i..].chars().next().expect("i is on a char boundary");
            pattern.push_str(&regex::escape(c.encode_utf8(&mut [0; 4])));
            i += c.len_utf8();
        }
    }
    pattern
}

/// The start of an error response's body, for a message. At most `max`
/// bytes and five seconds are spent, including a body that stalls or trickles.
/// Preserve bytes already read if the total deadline expires.
pub(crate) async fn error_body_excerpt(mut resp: reqwest::Response, max: usize) -> String {
    let mut body = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while body.len() < max {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let take = chunk.len().min(max - body.len());
                body.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    body.truncate(max);
    String::from_utf8_lossy(&body).trim().to_string()
}

#[cfg(test)]
mod bound_current_row_tests {
    use super::*;

    /// A bound row round-trips its file id and token, dots and colons in the
    /// token included; a plain `current`, a `{file}:current` and a label of
    /// another row are not bound rows.
    #[test]
    fn a_bound_current_row_carries_its_file_and_token() {
        for (file, token) in [
            ("55", "11"),
            ("01AB!12.x", "\"e:1.2\""),
            ("7", "3.1700000000"),
        ] {
            let id = bound_current_row(file, token);
            assert!(id.ends_with(":current"), "{id}");
            assert_eq!(
                bound_current_row_of(&id),
                Some((file, token.to_string())),
                "{id}"
            );
        }
        for other in [
            "current",
            "55:current",
            "55:3",
            ".:current",
            "55.zz:current",
        ] {
            assert_eq!(bound_current_row_of(other), None, "{other}");
        }
    }
}

#[cfg(test)]
mod gateway_left_unknown_tests {
    use super::*;

    /// A gateway's 502, 503 or 504 does not say whether the change behind
    /// it was applied; any other status is the server's own answer.
    #[test]
    fn only_a_gateway_status_leaves_a_change_unknown() {
        for code in [502u16, 503, 504] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            let unknown = gateway_left_unknown(status, "the restore of v1 of /f").expect("unknown");
            assert!(was_applied(&unknown), "{code}: {unknown:?}");
            let text = unknown.to_string();
            assert!(
                text.contains("the restore of v1 of /f") && text.contains(&code.to_string()),
                "{text}"
            );
        }
        for code in [200u16, 400, 403, 404, 409, 412, 429, 500, 501, 505] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert!(gateway_left_unknown(status, "x").is_none(), "{code}");
        }
    }
}

#[cfg(test)]
mod ranged_read_window_tests {
    use super::*;

    /// A server answering every request with `status`, `content_range` and
    /// a body of `0123456789` repeated (`Some(n)` times, or without end).
    async fn serve(
        status: u16,
        content_range: Option<&'static str>,
        repeats: Option<usize>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(move || async move {
            let chunk = || Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"0123456789"));
            let body = match repeats {
                Some(n) => axum::body::Body::from_stream(futures_util::stream::iter(
                    (0..n).map(move |_| chunk()),
                )),
                None => axum::body::Body::from_stream(futures_util::stream::repeat_with(chunk)),
            };
            let mut answer = axum::response::Response::builder().status(status);
            if let Some(range) = content_range {
                answer = answer.header("content-range", range);
            }
            answer.body(body).unwrap()
        });
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        format!("http://{addr}/")
    }

    async fn window(url: &str, offset: u64, len: u64) -> Result<Vec<u8>, ProviderError> {
        let resp = reqwest::get(url).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ranged_read_window(resp, offset, len, "test range read", "/f"),
        )
        .await
        .expect("the read stops at the window")
    }

    /// A 200 is the whole object: a window across chunk edges is cut out of
    /// it, and an object that never ends is read only up to the window.
    #[tokio::test]
    async fn a_whole_object_answer_is_read_only_up_to_the_window() {
        let endless = serve(200, None, None).await;
        assert_eq!(window(&endless, 25, 7).await.unwrap(), b"5678901");
        assert_eq!(window(&endless, 0, 3).await.unwrap(), b"012");
        let short = serve(200, None, Some(3)).await;
        assert_eq!(window(&short, 28, 10).await.unwrap(), b"89");
        assert!(window(&short, 40, 4).await.unwrap().is_empty());
    }

    /// A 206 must carry exactly its window: one byte more is refused as it
    /// arrives (an endless body included), one fewer once the body ended.
    #[tokio::test]
    async fn a_partial_answer_is_refused_past_or_short_of_its_window() {
        let exact = serve(206, Some("bytes 10-29/100"), Some(2)).await;
        assert_eq!(
            window(&exact, 10, 20).await.unwrap(),
            b"01234567890123456789"
        );
        let endless = serve(206, Some("bytes 10-29/100"), None).await;
        let over = window(&endless, 10, 20).await;
        assert!(
            matches!(&over, Err(ProviderError::ParallelRefused(m)) if m.contains("more than 20 bytes")),
            "{over:?}"
        );
        let short = serve(206, Some("bytes 10-39/100"), Some(2)).await;
        let cut = window(&short, 10, 30).await;
        assert!(
            matches!(&cut, Err(ProviderError::ParallelRefused(m)) if m.contains("sent 20 bytes instead of 30")),
            "{cut:?}"
        );
        let other = serve(206, Some("bytes 0-19/100"), Some(2)).await;
        assert!(matches!(
            window(&other, 10, 20).await,
            Err(ProviderError::ParallelRefused(_))
        ));
    }
}

#[cfg(test)]
mod error_body_excerpt_tests {
    use super::*;
    use futures_util::StreamExt;

    /// An error page that never ends still yields its first bytes, at once.
    #[tokio::test]
    async fn an_endless_error_body_is_read_only_up_to_the_excerpt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(|| async {
            let endless = futures_util::stream::repeat_with(|| {
                Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"error page "))
            });
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::body::Body::from_stream(endless),
            )
        });
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let excerpt = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            error_body_excerpt(resp, 200),
        )
        .await
        .expect("the excerpt stops at its limit");
        assert_eq!(excerpt.len(), 200, "{excerpt:?}");
        assert!(excerpt.starts_with("error page error page"), "{excerpt:?}");
    }

    #[tokio::test]
    async fn a_stalled_error_body_returns_its_prefix_within_the_total_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(|| async {
            let stream = futures_util::stream::once(async {
                Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"error page"))
            })
            .chain(futures_util::stream::pending());
            (
                axum::http::StatusCode::BAD_GATEWAY,
                axum::body::Body::from_stream(stream),
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        // No short client read timeout: the excerpt's own total bound must win.
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let excerpt = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            error_body_excerpt(resp, 200),
        )
        .await
        .expect("a stalled error must not delay its known status indefinitely");
        assert_eq!(excerpt, "error page");
        server.abort();
    }

    #[tokio::test]
    async fn a_trickling_error_does_not_restart_the_total_deadline_for_each_chunk() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(|| async {
            let stream = futures_util::stream::unfold((), |()| async {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"x")), ()))
            });
            (
                axum::http::StatusCode::BAD_GATEWAY,
                axum::body::Body::from_stream(stream),
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let excerpt = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            error_body_excerpt(resp, 200),
        )
        .await
        .expect("fresh chunks must not restart the five-second deadline");
        assert!(!excerpt.is_empty());
        assert!(
            excerpt.len() < 200,
            "the time limit must win before the byte limit"
        );
        server.abort();
    }
}

/// GAP-A10: Sanitize API error response bodies to prevent leaking sensitive data.
/// Truncates to first line (max 200 chars), strips potential tokens/keys.
/// Truncate an already-unescaped error line and run the shared secret-scrubbing
/// pipeline without performing a second XML entity decode.
pub(crate) fn sanitize_plain_error(body: &str) -> String {
    let first_line = body.lines().next().unwrap_or("unknown error");
    // Apply the same regex-based sanitization used by the AI pipeline
    // (covers sk-*, Bearer tokens, x-api-key, Google key= params), before the
    // cut: half a key no longer looks like one.
    let clean = crate::ai::sanitize_error_message(first_line);
    if clean.len() <= 200 {
        return clean;
    }
    let boundary = clean
        .char_indices()
        .take_while(|&(i, _)| i <= 200)
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(200);
    format!("{}...", &clean[..boundary])
}

pub fn sanitize_api_error(body: &str) -> String {
    // Fully decoded before scrubbing: decoded once, a twice-escaped
    // separator (`&amp;amp;key=`) stays `&amp;key=` and no rule sees the
    // `&` in front of the parameter.
    match fully_unescaped(body) {
        Some(decoded) => sanitize_plain_error(&decoded),
        None => deeply_escaped_reply(body.len()),
    }
}

/// What an error shows of a reply escaped deeper than `fully_unescaped`
/// decodes: its size only.
pub(crate) fn deeply_escaped_reply(bytes: usize) -> String {
    format!("a reply of {bytes} bytes, not shown: it is escaped more than {ESCAPE_LAYERS_DECODED} times")
}

/// Transfer optimization hints: per-provider capability advertisement
#[derive(Debug, Clone, Serialize)]
pub struct TransferOptimizationHints {
    pub supports_multipart: bool,
    pub multipart_threshold: u64,
    pub multipart_part_size: u64,
    pub multipart_max_parallel: u8,
    /// Most parts one multipart upload may carry when the provider allows
    /// fewer than the 10000 of the S3 specification (Scaleway: 1000). `None`
    /// means the specification limit. The DAG grows the part size to stay
    /// within it, as the legacy upload path does.
    pub multipart_max_parts: Option<u64>,
    /// Largest part an S3 upload may take when the DAG rounds the part size up
    /// to the delta grid of the file, which a later delta upload needs. `None`
    /// means the parts follow no grid.
    pub multipart_delta_part_max: Option<u64>,
    pub supports_resume_download: bool,
    pub supports_resume_upload: bool,
    pub supports_range_download: bool,
    pub supports_server_checksum: bool,
    pub preferred_checksum_algo: Option<String>,
    pub supports_compression: bool,
    pub supports_delta_sync: bool,
    pub delta_sync_eligible: bool,
    pub delta_sync_active: bool,
    pub delta_sync_note: Option<String>,
    /// Largest single file the provider accepts, in bytes, when its own
    /// documentation states one. `None` means no documented limit, never
    /// "unlimited" and never a guess: an invented cap would tell the user a
    /// file cannot be uploaded when it can (#347).
    pub max_file_size: Option<u64>,
    /// Longest file name the provider accepts, in UTF-8 bytes, when documented.
    pub max_name_bytes: Option<u32>,
    /// Longest file name the provider accepts, in characters, when documented.
    pub max_name_chars: Option<u32>,
    /// Longest whole path (or object key) the provider accepts, in UTF-8
    /// bytes, when the documentation states the limit for the path rather
    /// than for one name.
    pub max_path_bytes: Option<u32>,
    /// The same, in characters.
    pub max_path_chars: Option<u32>,
}

impl Default for TransferOptimizationHints {
    fn default() -> Self {
        Self {
            supports_multipart: false,
            multipart_threshold: 0,
            multipart_part_size: 0,
            multipart_max_parallel: 1,
            multipart_max_parts: None,
            multipart_delta_part_max: None,
            supports_resume_download: false,
            supports_resume_upload: false,
            supports_range_download: false,
            supports_server_checksum: false,
            preferred_checksum_algo: None,
            supports_compression: false,
            supports_delta_sync: false,
            delta_sync_eligible: false,
            delta_sync_active: false,
            delta_sync_note: None,
            max_file_size: None,
            max_name_bytes: None,
            max_name_chars: None,
            max_path_bytes: None,
            max_path_chars: None,
        }
    }
}

/// Single-file and file-name limits a provider documents itself (#347).
///
/// The Compare tab warns about a file that exceeds them before a sync, so a
/// value here must make that warning TRUE for every user of the provider. The
/// rules that follow from it, applied to the official pages cited below
/// (read 2026-09-24):
///
/// - Only the provider's own documentation counts. No value = no warning.
/// - A plan-dependent limit uses the highest plan: a file above it cannot fit
///   on any plan, whatever the user pays for.
/// - When two official pages disagree, the larger value wins.
/// - "GB" and "TB" are read as GiB and TiB, the larger reading.
/// - A limit stated for the whole path or object key goes in the path fields,
///   checked against the destination path, not against the file name.
/// - Limits an operator can change (OpenStack Swift, self-hosted GitLab) and
///   plans with a "custom" ceiling are left out.
///
/// S3 is not here: the AWS limits hold only for AWS, so the S3 provider sets
/// them itself when its endpoint is AWS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DocumentedFileLimits {
    pub max_file_size: Option<u64>,
    pub max_name_bytes: Option<u32>,
    pub max_name_chars: Option<u32>,
    pub max_path_bytes: Option<u32>,
    pub max_path_chars: Option<u32>,
}

const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;

pub fn documented_file_limits(provider: ProviderType) -> DocumentedFileLimits {
    let size = |bytes: u64| DocumentedFileLimits {
        max_file_size: Some(bytes),
        ..Default::default()
    };
    match provider {
        // "Maximum file size: 5,120 GB"
        // https://developers.google.com/workspace/drive/api/reference/rest/v3/files/create
        ProviderType::GoogleDrive => size(5120 * GIB),
        // API: photos 200 MB, videos 20 GB; "The file name, including the file
        // extension, shouldn't be more than 255 characters."
        // https://developers.google.com/photos/library/guides/upload-media
        // https://developers.google.com/photos/library/reference/rest/v1/mediaItems/batchCreate
        ProviderType::GooglePhotos => DocumentedFileLimits {
            max_file_size: Some(20 * GIB),
            max_name_chars: Some(255),
            ..Default::default()
        },
        // Help center: 2 TB (2,199,019,061,248 bytes) per file; the API spec
        // says 350 GB per upload session. The larger one, by the rule above.
        // https://help.dropbox.com/sync/upload-limitations
        ProviderType::Dropbox => size(2_199_019_061_248),
        // "250 GB - File upload limit"; "The entire decoded file path,
        // including the file name, can't exceed 400 characters."
        // https://learn.microsoft.com/en-us/office365/servicedescriptions/sharepoint-online-service-description/sharepoint-online-limits
        // https://support.microsoft.com/en-us/onedrive/what-are-file-path-length-limits
        ProviderType::OneDrive => DocumentedFileLimits {
            max_file_size: Some(250 * GIB),
            max_path_chars: Some(400),
            ..Default::default()
        },
        // Highest plan "Enterprise Advanced: 500 GB"; "Box only supports file
        // or folder names that are 255 characters or less."
        // https://support.box.com/hc/en-us/articles/360043697314
        // https://support.box.com/hc/en-us/articles/360044196773
        ProviderType::Box => DocumentedFileLimits {
            max_file_size: Some(500 * GIB),
            max_name_chars: Some(255),
            ..Default::default()
        },
        // No size limit beyond free storage; "All filenames must be between 1
        // and 255 characters". https://proton.me/support/drive-filenames
        ProviderType::Proton => DocumentedFileLimits {
            max_name_chars: Some(255),
            ..Default::default()
        },
        // Free 2 GB, Premium "up to 100 GB each".
        // https://www.4shared.com/web/helpCenter/ffqSEuqpUce
        ProviderType::FourShared => size(100 * GIB),
        // Highest plan "Business Plan: ... a single file of up to 250 GB".
        // https://help.zoho.com/portal/en/kb/workdrive/manage-files-and-folders/articles/upload-large-files-in-chunks
        ProviderType::ZohoWorkdrive => size(250 * GIB),
        // Highest plan "Ultimate: 100GB per file".
        // https://help.internxt.com/en/articles/6534031
        ProviderType::Internxt => size(100 * GIB),
        // "1000 GB per file sent via the desktop app, the web app, and the API"
        // https://www.infomaniak.com/en/support/faq/2387/manage-kdrive-storage
        ProviderType::KDrive => size(1000 * GIB),
        // No size limit; "The maximum file name length is 255 characters,
        // and the total path length cannot exceed 1023 characters."
        // https://koofr.eu/help/koofr_files/what-is-the-max-file-name-length-on-koofr/
        ProviderType::Koofr => DocumentedFileLimits {
            max_name_chars: Some(255),
            max_path_chars: Some(1023),
            ..Default::default()
        },
        // "With any Yandex 360 plan: 50 GB."
        // https://yandex.com/support/disk/uploading.html
        ProviderType::YandexDisk => size(50 * GIB),
        // "Maximum size of a block blob | 50,000 x 4,000 MiB"; a blob name
        // "cannot be more than 1,024 characters long".
        // https://learn.microsoft.com/en-us/azure/storage/blobs/scalability-targets
        // https://learn.microsoft.com/en-us/rest/api/storageservices/naming-and-referencing-containers--blobs--and-metadata
        ProviderType::Azure => DocumentedFileLimits {
            max_file_size: Some(50_000 * 4_000 * (1 << 20)),
            max_path_chars: Some(1024),
            ..Default::default()
        },
        // "Large files can range in size from 5 MB to 10 TB."; "Names should be
        // a UTF-8 string up to 1024 bytes".
        // https://www.backblaze.com/docs/cloud-storage-large-files
        // https://www.backblaze.com/docs/cloud-storage-files
        ProviderType::Backblaze => DocumentedFileLimits {
            max_file_size: Some(10 * TIB),
            max_path_bytes: Some(1024),
            ..Default::default()
        },
        // Size is plan-dependent up to "Custom"; public_id "Can be up to 255
        // characters". https://cloudinary.com/documentation/image_upload_api_reference
        ProviderType::Cloudinary => DocumentedFileLimits {
            max_name_chars: Some(255),
            ..Default::default()
        },
        // No plan caps a single file, total storage does; "1-255 characters
        // after trimming" for a file name (folder segments: 100).
        // https://dosya.dev/developer/api/
        // https://help.dosya.dev/developers/api-rename-file
        ProviderType::Dosya => DocumentedFileLimits {
            max_name_chars: Some(255),
            ..Default::default()
        },
        // No limit to warn about, each for a stated reason. The match has no
        // wildcard on purpose: a new provider type does not compile until
        // someone answers for it.
        //
        // Set by the provider itself, on AWS endpoints only (AWS_S3_FILE_LIMITS).
        ProviderType::S3 => DocumentedFileLimits::default(),
        // Decided by each server or by the operator, not by a service.
        ProviderType::Ftp
        | ProviderType::Ftps
        | ProviderType::Sftp
        | ProviderType::Scp
        | ProviderType::WebDav
        | ProviderType::Swift
        | ProviderType::GitLab
        | ProviderType::Immich => DocumentedFileLimits::default(),
        // Documented as unlimited, or unlimited on the highest plan.
        ProviderType::Mega | ProviderType::Filen | ProviderType::FileLu => {
            DocumentedFileLimits::default()
        }
        // No official number found (marketing page only, site not readable,
        // or custom plans without a stated ceiling).
        ProviderType::PCloud
        | ProviderType::Jottacloud
        | ProviderType::DrimeCloud
        | ProviderType::OpenDrive
        | ProviderType::ImageKit
        | ProviderType::Uploadcare
        | ProviderType::Twake => DocumentedFileLimits::default(),
        // Two write paths with two limits: a repository file goes through the
        // Contents API (100 MB, refused by the provider itself before the
        // upload, github/mod.rs MAX_CONTENT_SIZE), a release asset has 2 GiB.
        // One number per provider type would warn wrongly on one of them.
        // https://docs.github.com/en/rest/repos/contents#create-or-update-file-contents
        // https://docs.github.com/en/repositories/releasing-projects-on-github/about-releases
        ProviderType::GitHub => DocumentedFileLimits::default(),
        // Not a remote a sync uploads to through this path.
        ProviderType::AeroCloud
        | ProviderType::AeroVaultMount
        | ProviderType::Peer
        | ProviderType::Mtp
        | ProviderType::Local => DocumentedFileLimits::default(),
    }
}

/// AWS S3: "Maximum object size | 48.8 TiB", which is 10,000 parts of 5 GiB,
/// 50,000 GiB exactly (the upload page rounds it to "50 TB"); an object key
/// has "a maximum length of 1,024 bytes", prefix included.
/// https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html
/// https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-keys.html
pub const AWS_S3_FILE_LIMITS: DocumentedFileLimits = DocumentedFileLimits {
    max_file_size: Some(50_000 * GIB),
    max_name_bytes: None,
    max_name_chars: None,
    max_path_bytes: Some(1024),
    max_path_chars: None,
};

impl TransferOptimizationHints {
    /// Fill the limits the provider left empty from `limits`.
    pub fn with_documented_limits(mut self, limits: DocumentedFileLimits) -> Self {
        self.max_file_size = self.max_file_size.or(limits.max_file_size);
        self.max_name_bytes = self.max_name_bytes.or(limits.max_name_bytes);
        self.max_name_chars = self.max_name_chars.or(limits.max_name_chars);
        self.max_path_bytes = self.max_path_bytes.or(limits.max_path_bytes);
        self.max_path_chars = self.max_path_chars.or(limits.max_path_chars);
        self
    }
}

/// Execution model the Core DAG provider executor may use for file transfers.
///
/// `LockedSingle` is the conservative default for providers whose trait object is
/// protected by the GUI session mutex for the whole file. Providers should only
/// return `HttpClonePool` when `clone_for_transfer()` produces an independent
/// transfer-capable instance backed by a cloneable HTTP client or equivalent
/// real resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTransferExecutorKind {
    LockedSingle,
    HttpClonePool,
    /// SFTP file-level parallelism via N **independent** SSH connections
    /// re-dialled from a retained secure connection spec (PD-SFTP-1, same
    /// model as the FTP pool). Distinct from `HttpClonePool` so the
    /// session pool / metrics label the transport as SFTP, never HTTP.
    SftpConnectionPool,
    /// FTP file-level + intra-file parallelism via N **independent** FTP
    /// control+data connections re-dialled from a retained connection spec
    /// (PD-FTP-1, the FTP mirror of `SftpConnectionPool`). Distinct so the
    /// session pool / metrics label the transport as FTP, never HTTP.
    FtpConnectionPool,
}

/// Execution model the Core DAG scanner may use for remote list/checker work.
///
/// This is intentionally separate from file transfer execution: a provider may
/// support clone-backed transfers before its list/stat/checksum path has been
/// audited for concurrent use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderListExecutorKind {
    LockedSingle,
    HttpClonePool,
}

/// Why a share link is refused for a folder row, or `None` when the provider
/// can share one. An object store signs a link for one object: its folders
/// are key prefixes, so a link made for the folder row `reports` would sign
/// the object `reports`, a file the user did not choose, whenever one exists
/// beside the folder. The file list hides the item for the same providers
/// (`sharesFoldersByLink` in `src/types.ts`); this refusal does not depend on
/// that.
pub fn folder_share_link_refusal(
    provider_type: ProviderType,
    path: &str,
    is_dir: bool,
) -> Option<String> {
    let signs_one_object = matches!(
        provider_type,
        ProviderType::S3 | ProviderType::Backblaze | ProviderType::Azure
    );
    (is_dir && signs_one_object).then(|| {
        format!(
            "{path}: a {provider_type} share link opens one file, and a folder there is a name prefix, so no link is made"
        )
    })
}

/// Options for creating a share link - provider-specific fields are optional.
/// An option the provider does not declare in `share_link_capabilities` is
/// refused by [`ShareLinkOptions::checked`] before the provider sees it: a
/// provider that ignored it made an open link of one asked to be restricted.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ShareLinkOptions {
    /// Link expiration in seconds from now (None = permanent/provider default)
    pub expires_in_secs: Option<u64>,
    /// Password protection (None = no password)
    pub password: Option<String>,
    /// Permission level: "view", "edit", "comment" (None = provider default)
    pub permissions: Option<String>,
}

impl ShareLinkOptions {
    /// The password to send: an empty one is none.
    pub(crate) fn sent_password(&self) -> Option<&str> {
        self.password
            .as_deref()
            .filter(|password| !password.is_empty())
    }

    /// The options as asked for, or an error when the provider cannot honour
    /// one: an expiry, a password or an access level `capabilities` does not
    /// declare (Google Drive and MEGA made a permanent, open link of one asked
    /// to expire), or an expiry that lands on no date (every provider turns
    /// the duration into a date, and one past what a date holds overflows that
    /// arithmetic or drops the expiry). Plain view access is no option: it is
    /// what every link gives.
    pub fn checked(self, capabilities: &ShareLinkCapabilities) -> Result<Self, ProviderError> {
        let refused = |what: &str| {
            Err(ProviderError::NotSupported(format!(
                "This provider's share links cannot carry {what}, so no link is made"
            )))
        };
        if self.expires_in_secs.is_some() && !capabilities.supports_expiration {
            return refused("an expiry");
        }
        if self.sent_password().is_some() && !capabilities.supports_password {
            return refused("a password");
        }
        if let Some(access) = self
            .permissions
            .as_deref()
            .filter(|access| *access != "view")
        {
            if !capabilities.supports_permissions
                || !capabilities
                    .available_permissions
                    .iter()
                    .any(|available| available == access)
            {
                return refused(&format!("{access} access"));
            }
        }
        if let Some(secs) = self.expires_in_secs {
            share_link_deadline(chrono::Utc::now(), secs)?;
        }
        Ok(self)
    }
}

/// The instant, in whole seconds, a link asked to live `secs` seconds from
/// `now` ends; an error when no date holds it (`secs` past `i64`, or a
/// timestamp past chrono's range), never "no expiry". Two days are kept free
/// before the last date: a time zone or a tolerance added to it would panic.
pub(crate) fn share_link_deadline(
    now: chrono::DateTime<chrono::Utc>,
    secs: u64,
) -> Result<chrono::DateTime<chrono::Utc>, ProviderError> {
    i64::try_from(secs)
        .ok()
        .and_then(|secs| now.timestamp().checked_add(secs))
        .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
        .filter(|at| chrono::DateTime::<chrono::Utc>::MAX_UTC - at >= chrono::Duration::days(2))
        .ok_or_else(|| {
            ProviderError::InvalidConfig(format!(
                "A share link cannot expire {secs} seconds from now: no date holds that"
            ))
        })
}

/// What a share link was asked to carry, as [`StatedShareLink::lacks`] reads it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AskedShareLink {
    pub edit: bool,
    pub password: bool,
    pub deadline: Option<chrono::DateTime<chrono::Utc>>,
}

impl AskedShareLink {
    pub(crate) fn of(options: &ShareLinkOptions) -> Result<Self, ProviderError> {
        Ok(Self {
            edit: options.permissions.as_deref() == Some("edit"),
            password: options.sent_password().is_some(),
            deadline: options
                .expires_in_secs
                .map(|secs| share_link_deadline(chrono::Utc::now(), secs))
                .transpose()?,
        })
    }

    /// Nothing asked for that a link already there could be missing, but
    /// for its access.
    pub(crate) fn is_plain(&self) -> bool {
        !self.password && self.deadline.is_none()
    }
}

/// A share link as its service states it. A service can take a request and
/// leave out, without an error, the restriction it was sent for (Drime did),
/// so a link is handed out only when this says it carries what was asked.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StatedShareLink {
    /// Whether it lets whoever opens it change something; `None` when the
    /// service does not say, which confirms neither.
    pub edit: Option<bool>,
    pub password: bool,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl StatedShareLink {
    /// What was asked for and this link does not carry.
    pub(crate) fn lacks(&self, asked: &AskedShareLink) -> Option<&'static str> {
        if asked.password && !self.password {
            Some("the password")
        } else if asked.deadline.is_some_and(|deadline| {
            !self.expires_at.is_some_and(|at| {
                at <= deadline + chrono::Duration::seconds(60) && at > chrono::Utc::now()
            })
        }) {
            Some("the expiry")
        } else if asked.edit && self.edit != Some(true) {
            Some("edit access")
        } else if !asked.edit && self.edit != Some(false) {
            Some("view-only access")
        } else {
            None
        }
    }

    /// Why a link already there is not the answer to `asked`, on a service
    /// that keeps one link per file. It is somebody's already: it is not
    /// changed, and an expired one is not opened again.
    pub(crate) fn in_the_way(
        &self,
        asked: &AskedShareLink,
        service: &str,
    ) -> Option<ProviderError> {
        let access = AskedShareLink {
            edit: asked.edit,
            ..Default::default()
        };
        let why = if self.expires_at.is_some_and(|at| at <= chrono::Utc::now()) {
            "a share link that has expired".to_string()
        } else {
            format!("a share link, without {}", self.lacks(&access)?)
        };
        Some(share_link_in_the_way(service, &why))
    }

    /// Like [`Self::in_the_way`], where the link there is never changed: it
    /// is the answer only when it already carries what was asked. Whether its
    /// password is the one asked for is not something a service tells.
    pub(crate) fn cannot_serve(
        &self,
        asked: &AskedShareLink,
        service: &str,
    ) -> Option<ProviderError> {
        self.in_the_way(asked, service).or_else(|| {
            let why = if asked.password && self.password {
                "a share link with a password, which may not be the one asked for".to_string()
            } else {
                format!("a share link, without {}", self.lacks(asked)?)
            };
            Some(share_link_in_the_way(service, &why))
        })
    }

    /// The expiry for a [`ShareLinkResult`] or a [`ShareLinkInfo`].
    pub(crate) fn expiry(&self) -> Option<String> {
        self.expires_at
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    }
}

/// The file already has `why` ("a share link ...") and keeps it.
pub(crate) fn share_link_in_the_way(service: &str, why: &str) -> ProviderError {
    ProviderError::Other(format!(
        "The file already has {why}, and {service} keeps one link per file; it was left as it is. Remove it first to make a new one"
    ))
}

/// A link made without `lacking`, after `removed` tried to take it back.
pub(crate) fn share_link_refused(
    service: &str,
    lacking: &str,
    removed: Result<(), ProviderError>,
) -> ProviderError {
    let removed = match removed {
        Ok(()) => "it was removed again".to_string(),
        Err(_) => format!("removing it failed too, so remove it in {service}"),
    };
    ProviderError::ServerError(format!(
        "{service} made the share link without {lacking}; {removed}"
    ))
}

/// [`share_link_refused`], on a service that keeps one link per file and
/// answers a request with the one there. A link somebody else made since our
/// look at the file cannot be told from ours, so the error says that it may
/// be the one removed.
pub(crate) fn shared_file_link_refused(
    service: &str,
    lacking: &str,
    removed: Result<(), ProviderError>,
) -> ProviderError {
    let was_removed = removed.is_ok();
    match share_link_refused(service, lacking, removed) {
        ProviderError::ServerError(refused) if was_removed => ProviderError::ServerError(format!(
            "{refused}. If someone else made a link to this file at the same moment, theirs was \
             removed and has to be made again"
        )),
        refused => refused,
    }
}

/// A refusal of a share link request as an error may show it: a service can
/// quote the password it refused.
pub(crate) fn share_link_refusal_text(body: &str, options: &ShareLinkOptions) -> String {
    let sent: Vec<String> = options
        .sent_password()
        .map(str::to_string)
        .into_iter()
        .collect();
    json_reply_without_sent_values(body, &sent)
        .unwrap_or_else(|| reply_with_a_sent_value(body.len()))
}

/// Result of creating a share link - contains the URL and optional metadata
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ShareLinkResult {
    /// The share link URL
    pub url: String,
    /// Password set on the link (for auto-generated passwords, e.g. Nextcloud)
    pub password: Option<String>,
    /// When the link expires (ISO 8601), if applicable
    pub expires_at: Option<String>,
}

/// Whether `id` can be placed in a URL path as a share-link id: the ids the
/// providers hand out are alphanumeric with `-` and `_`, so anything else is
/// refused rather than encoded.
pub(crate) fn is_link_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Advertised capabilities for share link advanced options
#[derive(Debug, Clone, Default, Serialize)]
pub struct ShareLinkCapabilities {
    pub supports_expiration: bool,
    pub supports_password: bool,
    pub supports_permissions: bool,
    pub available_permissions: Vec<String>,
    /// Whether this provider supports listing existing share links
    pub supports_list_links: bool,
    /// Whether this provider supports revoking share links
    pub supports_revoke: bool,
    /// The longest expiry, in seconds, the provider accepts for a link, or
    /// `None` when it states no limit. The modal offers no option above it, so
    /// a 30-day choice can no longer be clamped (or refused) without a word.
    pub max_expiration_secs: Option<u64>,
}

/// Information about an existing share link
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ShareLinkInfo {
    /// Provider-specific link identifier (for revocation)
    pub id: String,
    /// The share link URL
    pub url: String,
    /// When the link was created (ISO 8601)
    pub created_at: Option<String>,
    /// When the link expires (ISO 8601), None = permanent
    pub expires_at: Option<String>,
    /// Whether the link is password protected
    pub password_protected: bool,
    /// Permission level (e.g. "view", "edit")
    pub permissions: Option<String>,
}

/// Opaque handle to an in-progress multipart upload.
///
/// Returned by `StorageProvider::begin_multipart_upload` and consumed by
/// `upload_part`, `complete_multipart_upload`, and `abort_multipart_upload`.
/// The shape is intentionally provider-agnostic: `upload_id` holds whatever
/// the backend uses to identify a multipart session (S3 UploadId, B2
/// fileId, etc.), and `remote_path` echoes the destination key so the
/// runner can correlate handles with shaped-graph nodes.
#[derive(Clone, PartialEq, Eq)]
pub struct MultipartHandle {
    /// Provider-assigned multipart upload identifier (opaque string).
    pub upload_id: String,
    /// Destination remote path or key the handle is bound to.
    pub remote_path: String,
}

/// Phrase emitted when a persisted multipart handle is unbound or stale (e.g.
/// a legacy Nextcloud `webdav-chunked-v2` handle without destination binding, or
/// a handle whose profile root moved) and the caller must drop any stored
/// checkpoint before restarting the upload.
pub(crate) const MULTIPART_RESTART_UPLOAD_HINT: &str = "start the upload again";

/// Whether a multipart transfer error means the persisted handle itself cannot
/// be resumed, so any durable checkpoint holding it must be dropped rather than
/// kept for resume.
pub(crate) fn is_unresumable_multipart_handle_error(err: &ProviderError) -> bool {
    match err {
        ProviderError::Other(msg)
        | ProviderError::PermissionDenied(msg)
        | ProviderError::TransferFailed(msg) => msg.contains(MULTIPART_RESTART_UPLOAD_HINT),
        _ => false,
    }
}

impl std::fmt::Debug for MultipartHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Global redaction: Filen (and other providers) embed crypto/session
        // material in `upload_id`. Never print it in logs, panics, or Debug.
        f.debug_struct("MultipartHandle")
            .field("upload_id", &"<redacted>")
            .field("remote_path", &self.remote_path)
            .finish()
    }
}

/// Receipt for a single uploaded part of a multipart session.
///
/// Returned by `StorageProvider::upload_part` and passed back to
/// `complete_multipart_upload` so the backend can finalize the object.
/// `etag` carries whatever per-part token the protocol uses to verify the
/// part on completion (S3 ETag, B2 SHA-1, WebDAV ETag, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedPart {
    /// 1-based part number, as required by S3 and most multipart protocols.
    pub part_number: u32,
    /// Provider-issued verification tag for the uploaded part.
    pub etag: String,
}

/// The granularity at which each backend's listed modification times can be
/// compared, `None` when they cannot be. The match is exhaustive on purpose: a
/// new backend does not compile until somebody states what its dates are.
///
/// Measured from what each `list` puts in `RemoteEntry.modified` (audit of
/// 2026-09-25). A value is the granularity of a time with a known zone; it
/// says nothing about whether the time is the file's own mtime or its upload
/// time, which the one-way rule (`destination_is_current`) already absorbs.
/// `None` is declared for a date with no zone, a localized display string, a
/// shape nothing reads, or no date at all.
pub fn declared_mtime_precision(provider: ProviderType) -> Option<std::time::Duration> {
    use std::time::Duration;
    const SECOND: Option<Duration> = Some(Duration::from_secs(1));
    const MILLI: Option<Duration> = Some(Duration::from_millis(1));
    const MICRO: Option<Duration> = Some(Duration::from_micros(1));
    const NANO: Option<Duration> = Some(Duration::from_nanos(1));
    match provider {
        // Without a session nothing says whether MLSD (UTC, seconds) or LIST
        // (server-local, no zone) will be read; `FtpProvider` answers per
        // session and the legacy `FtpManager` only reads LIST.
        ProviderType::Ftp | ProviderType::Ftps => None,
        // `attrs.mtime`, Unix seconds.
        ProviderType::Sftp => SECOND,
        // `ls --full-time`, read to the second; `scp -p` stamps seconds.
        ProviderType::Scp => SECOND,
        // `getlastmodified`, RFC 1123.
        ProviderType::WebDav => SECOND,
        // `LastModified` carries milliseconds, but the ListObjects value is
        // the upload time and whole seconds are what the sync compares.
        ProviderType::S3 => SECOND,
        // A sync configuration, never a storage backend of its own.
        ProviderType::AeroCloud => None,
        // `modifiedTime`, RFC 3339 with milliseconds.
        ProviderType::GoogleDrive => MILLI,
        // `server_modified`, whole seconds.
        ProviderType::Dropbox => SECOND,
        // `lastModifiedDateTime`, RFC 3339.
        ProviderType::OneDrive => SECOND,
        // Native: node `ts`, Unix seconds. `MegaCmdProvider` overrides this:
        // `mega-ls -l` prints a date with no zone.
        ProviderType::Mega => SECOND,
        // `claimedModificationTime`, milliseconds.
        ProviderType::Proton => MILLI,
        // `modified_at`, RFC 3339 with an offset.
        ProviderType::Box => SECOND,
        // `modified`, RFC 2822.
        ProviderType::PCloud => SECOND,
        // `Last-Modified`, RFC 1123.
        ProviderType::Azure => SECOND,
        // `lastModified` in milliseconds, cut to seconds.
        ProviderType::Filen => SECOND,
        // `modified` passed through with a shape nothing in the code pins.
        ProviderType::FourShared => None,
        // `modified_time_i18` is a localized display string.
        ProviderType::ZohoWorkdrive => None,
        // `modificationTime`, ISO 8601 with milliseconds.
        ProviderType::Internxt => MILLI,
        // `last_modified_at`, Unix seconds.
        ProviderType::KDrive => SECOND,
        // `<modified>`, parsed to seconds.
        ProviderType::Jottacloud => SECOND,
        // `updated_at`, parsed to seconds.
        ProviderType::DrimeCloud => SECOND,
        // `uploaded` is US Eastern `YYYY-MM-DD HH:MM:SS`, now read as UTC
        // (`filelu::filelu_time_to_utc`), but it is the upload's time, never
        // the file's, and baselines written before that fix hold it 4 or 5
        // hours early: a comparable time would read every such file as
        // changed on the server. FileLu stays size-only.
        ProviderType::FileLu => None,
        // `modified` in milliseconds, cut to seconds.
        ProviderType::Koofr => SECOND,
        // `DateModified`, Unix seconds.
        ProviderType::OpenDrive => SECOND,
        // `modified`, RFC 3339 with an offset.
        ProviderType::YandexDisk => SECOND,
        // The Contents API lists no date; only `stat` looks one up.
        ProviderType::GitHub => None,
        ProviderType::GitLab => None,
        // `last_modified`, microseconds in UTC.
        ProviderType::Swift => MICRO,
        // `creationTime`, RFC 3339.
        ProviderType::GooglePhotos => SECOND,
        // `fileModifiedAt`, milliseconds.
        ProviderType::Immich => MILLI,
        // `updatedAt`, milliseconds.
        ProviderType::ImageKit => MILLI,
        // `datetime_uploaded`, microseconds.
        ProviderType::Uploadcare => MICRO,
        // `uploadTimestamp`, milliseconds.
        ProviderType::Backblaze => MILLI,
        // `created_at`, whole seconds.
        ProviderType::Cloudinary => SECOND,
        // `updated_at`, Unix seconds: the source time an upload sent in
        // `X-Dosya-Source-Mtime`, which cannot be changed afterwards.
        ProviderType::Dosya => SECOND,
        // Vault entries carry no date.
        ProviderType::AeroVaultMount => None,
        // The peer's own file mtime, RFC 3339 with nanoseconds.
        ProviderType::Peer => NANO,
        // libmtp reports bare Unix seconds, WPD nothing, gvfs RFC 3339: the
        // backend is chosen at run time and two of the three do not read.
        ProviderType::Mtp => None,
        // The file's own mtime, read with nanoseconds and listed in RFC 3339
        // with them; an upload sets it from the source.
        ProviderType::Local => NANO,
        // `updated_at`, RFC 3339 (Cozy); uploads write the local mtime to
        // the second.
        ProviderType::Twake => SECOND,
    }
}

/// The measurement note of the Filen Desktop presets (S3 and WebDAV): both are
/// `rclone serve` bridges on this machine with a local cache in front of Filen.
pub const FILEN_DESKTOP_BRIDGE_NOTE: &str = "Filen Desktop preset: these figures measure the local Filen Desktop bridge and its cache, not the Filen servers. The bridge answers an upload from its cache and sends it on to Filen afterwards; a write-back wait printed apart is that send.";

/// An upload the provider started but never finished, still holding storage
/// on the server until it is cancelled. Returned by
/// [`StorageProvider::list_abandoned_uploads`]; `id` is the provider's own
/// handle for [`StorageProvider::cancel_abandoned_upload`], `path` is the
/// remote path with a leading `/` like every other API in this crate, and
/// `started_at_millis` is when the upload began, when the provider knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbandonedUpload {
    pub id: String,
    pub path: String,
    pub started_at_millis: Option<i64>,
}

/// Default minimum age of an abandoned upload before `cleanup` may cancel
/// it. Separate from the `.aerotmp` threshold because a large-file upload
/// can legitimately run for hours, and cancelling one destroys the transfer
/// it belongs to.
pub const ABANDONED_UPLOAD_DEFAULT_MIN_AGE_SECS: i64 = 24 * 60 * 60;

/// Whether an abandoned upload is old enough to cancel: its start time is
/// known, not in the future and not negative, and its age is at least
/// `min_age_secs` (`>=`, so an upload exactly at the threshold counts).
/// An unknown start time is never stale: it is reported but never cancelled,
/// because it cannot be proven abandoned.
pub fn abandoned_upload_is_stale(
    started_at_millis: Option<i64>,
    now_millis: i64,
    min_age_secs: i64,
) -> bool {
    let Some(started) = started_at_millis else {
        return false;
    };
    if started < 0 {
        return false;
    }
    let age_ms = now_millis.saturating_sub(started);
    age_ms >= min_age_secs.max(0).saturating_mul(1000)
}

/// Whether a fresh identity capture of the one directory `path` still
/// names `identity`, the one captured before: `Ok` when it does, the
/// capture's error when it failed, `NotFound` when the path now holds
/// another directory or none, so nothing is removed.
pub(crate) fn still_the_captured_folder(
    mut now: Vec<Result<Option<String>, ProviderError>>,
    path: &str,
    identity: &str,
) -> Result<(), ProviderError> {
    match (now.pop(), now.is_empty()) {
        (Some(Ok(Some(id))), true) if id == identity => Ok(()),
        (Some(Err(e)), true) => Err(e),
        _ => Err(ProviderError::NotFound(path.to_string())),
    }
}

/// Unified storage provider trait
///
/// All storage backends must implement this trait to be used with AeroFTP.
/// This enables protocol-agnostic file operations and makes it easy to add
/// new storage providers in the future.
///
/// Note: Some trait methods are not yet used but are part of the planned API
/// for future features (Properties dialog, chmod support, etc.)
#[async_trait]
#[allow(dead_code)]
pub trait StorageProvider: Send + Sync {
    /// Backend-only provenance of the credential actually used by connect.
    /// Dynamic token sources verify their sealed owner on every call. No raw
    /// token or unkeyed credential hash may cross IPC from this material.
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        Ok(None)
    }

    /// The one spelling of `path` among those this provider reads as the same
    /// resource. A provider whose files live under a root found at connect
    /// time (WebDAV on Nextcloud: `/remote.php/dav/files/<user>/`) reads
    /// `/docs` and `<root>docs` as one folder, so a layer that compares paths
    /// (the crypt overlay's folder) must compare this form. Relative paths
    /// and providers with a single spelling are returned unchanged.
    fn canonical_path(&self, path: &str) -> String {
        path.to_string()
    }

    /// The folders, besides `canonical_path("/")`, whose paths this provider
    /// reads as the same paths without them: a WebDAV URL that already ends
    /// in the files root reads `<root>/docs` as `/docs`. A layer that must
    /// recognize a path in every spelling (the raw-write guard) reads it with
    /// each. Empty for providers with a single spelling.
    fn root_aliases(&self) -> Vec<String> {
        Vec::new()
    }

    /// Downcast to concrete provider type for provider-specific operations
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    /// Get the provider type identifier
    fn provider_type(&self) -> ProviderType;

    /// The provider owns the upload retry budget, including individual parts.
    /// Executors must not wrap it in whole-file retries: those multiply the
    /// budget and may duplicate versions after an ambiguous upload response.
    fn manages_upload_retries(&self) -> bool {
        http_retry::manages_upload_retries_for(self.provider_type())
    }

    /// Get display name for this provider instance
    fn display_name(&self) -> String;

    /// Folders a used-storage scan of `root` walks. The default is `root`
    /// itself. A provider whose root is not one tree of the user's own files
    /// (Proton Drive lists shared views and other people's files beside them)
    /// names the folders that are the user's storage instead.
    fn used_scan_roots(&self, root: &str) -> Vec<String> {
        vec![root.to_string()]
    }

    /// Get the authenticated account email/username (if available after connect)
    fn account_email(&self) -> Option<String> {
        None
    }

    /// Non-secret authenticated namespace for sync, resume and transfer authority,
    /// when an account label alone omits the actual account, device, mount or
    /// client namespace.
    fn sync_namespace_identity(&self) -> Option<String> {
        None
    }

    /// Account identity that survives reconnects and can scope AeroCloud
    /// transfer receipts. A connection-local sync identity is not sufficient:
    /// providers with no durable provider ID must return their documented
    /// account compatibility key, or `None` when no such key exists.
    fn durable_account_identity(&self) -> Option<String> {
        self.sync_namespace_identity()
    }

    /// Raised once the tree this session reads and writes is no longer the
    /// one it connected to (GitHub switching to a working branch after a
    /// protected-branch refusal). From then on the provider itself refuses
    /// every write of the session (`TargetChanged`), whoever holds it: a
    /// plan made against the previous tree stops at its next write, and a
    /// new connection is a new provider. The GUI target reads the flag
    /// without the provider lock, at every pin and target read
    /// (`ProviderState::observe_target_poison`), and moves its epoch once,
    /// so the page reads the target again before a compare can use a
    /// listing of the previous tree.
    fn target_poison(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        None
    }

    /// The container this connection opened, for a provider that chooses it at
    /// each connect from what the account lists. `None` when the profile alone
    /// says what is opened.
    fn opened_container(&self) -> Option<String> {
        None
    }

    /// Stable identity for the process-global transfer governor. Prefer the
    /// case-sensitive authenticated namespace, then fall back to the account
    /// display label. Implementations with richer authority data may override
    /// this default.
    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        let mut endpoint = crate::transfer_dag::EndpointIdentity::new(
            self.provider_type().to_string(),
            self.display_name(),
            self.account_email().unwrap_or_default(),
        );
        if let Some(identity) = self.sync_namespace_identity() {
            endpoint.account = identity;
        }
        endpoint
    }

    /// Connect to the storage backend
    async fn connect(&mut self) -> Result<(), ProviderError>;

    /// Disconnect from the storage backend
    async fn disconnect(&mut self) -> Result<(), ProviderError>;

    /// Check if currently connected
    fn is_connected(&self) -> bool;

    /// List files and directories in the given path
    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError>;

    /// Readable entries for an interactive listing. Partial results must report
    /// a warning. Never use this method to prove absence, completeness or emptiness;
    /// internal walks and protected operations keep using `list`.
    async fn list_for_display(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        self.list(path).await
    }

    /// [`Self::list`] for a scan that can delete what the listing does not
    /// name. The flag is true when the provider left out rows it could not
    /// read: such a scan is incomplete. A wrapper forwards it.
    async fn list_with_gaps(
        &mut self,
        path: &str,
    ) -> Result<(Vec<RemoteEntry>, bool), ProviderError> {
        Ok((self.list(path).await?, false))
    }

    /// Get current working directory
    async fn pwd(&mut self) -> Result<String, ProviderError>;

    /// The absolute path this session opens for `path`, as the server
    /// resolves it. A second channel to the same server (the native rsync
    /// exec of a delta transfer) resolves a relative name against its own
    /// login folder, not this session's working directory, so it must be
    /// handed this path to read the same file. An absolute `path` comes back
    /// as is; a provider that cannot resolve a relative one says so.
    async fn server_absolute_path(&mut self, path: &str) -> Result<String, ProviderError> {
        if path.starts_with('/') {
            Ok(path.to_string())
        } else {
            Err(ProviderError::NotSupported(format!(
                "resolve the relative remote path {path}"
            )))
        }
    }

    /// The login folder the connect observed, when the protocol has one the
    /// client can name without asking the server (`~` is unreliable on FTP,
    /// so the post-login `PWD` is kept). `None` when unknown: callers fall
    /// back to resolving `~` through the session.
    fn login_folder_hint(&self) -> Option<String> {
        None
    }

    /// Change current directory
    async fn cd(&mut self, path: &str) -> Result<(), ProviderError>;

    /// Go to parent directory
    async fn cd_up(&mut self) -> Result<(), ProviderError>;

    /// Stand again in `folder`, a folder [`Self::pwd`] reported before the
    /// session moved (a folder transfer walks its tree with [`Self::cd`]).
    ///
    /// The default enters it with [`Self::cd`]. A provider whose reports may
    /// be relative overrides it: a relative report names the folder only from
    /// where it was read, so from anywhere else `cd` would enter another one.
    async fn return_to_folder(&mut self, folder: &str) -> Result<(), ProviderError> {
        self.cd(folder).await
    }

    /// Download a file to local path
    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError>;

    /// [`Self::download`] for a caller that already knows the file size (a
    /// listing entry, its own stat). A provider that would otherwise ask the
    /// server for the size before deciding on a multi-stream download uses
    /// the hint instead, and skips that round trip when the hint is below the
    /// multi-thread cutoff; an unknown size (`None`) keeps the probe. The
    /// default is plain `download`.
    async fn download_with_size_hint(
        &mut self,
        remote_path: &str,
        local_path: &str,
        size_hint: Option<u64>,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let _ = size_hint;
        self.download(remote_path, local_path, on_progress).await
    }

    /// The caller saw a refusal and the next `download` reads a moved object. A
    /// provider that has no time in its response (FTP, Koofr) reads it around the
    /// transfer then; the others hand over the time their response carried.
    fn expect_moved_source(&mut self) {}

    /// The provider's own parallel path was refused in the download that just
    /// ended. A caller that retries the entry says so with
    /// [`Self::expect_moved_source`]: a new download forgets it, and would read
    /// the moved object in windows that carry no time.
    fn download_was_refused(&self) -> bool {
        false
    }

    /// The digest a download of `remote_path` is compared with, if there is one.
    /// Any failure to read it only leaves the file unchecked.
    async fn content_digest(
        &mut self,
        remote_path: &str,
        size_hint: Option<u64>,
    ) -> Option<content_check::ContentDigest> {
        if !content_check::worth_asking(self.provider_type()) {
            return None;
        }
        let limit = content_check::reading_limit(size_hint);
        let digests = tokio::time::timeout(limit, self.checksum(remote_path))
            .await
            .ok()?
            .ok()?;
        content_check::ContentDigest::strongest(&digests)
    }

    /// [`Self::download_with_size_hint`], compared with the hash the server
    /// publishes before the file is published. A difference is read once more:
    /// the same digest means the bytes are wrong, and the file fails. A digest that
    /// moved means the object was replaced, which gets one more download. One that
    /// moves again is a file being written, which no hash can vouch for: a copy of
    /// it is taken unchecked, as it always was, and the log says so.
    /// With no hash to compare, size alone decides, as it always did.
    async fn download_checked(
        &mut self,
        remote_path: &str,
        local_path: &str,
        size_hint: Option<u64>,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.download_checked_preflight(remote_path, local_path, size_hint, on_progress)
            .await
    }

    /// The standard first attempt, also used by S3 when ranges are possible.
    async fn download_checked_preflight(
        &mut self,
        remote_path: &str,
        local_path: &str,
        size_hint: Option<u64>,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        seen_local::ensure_not_refused(local_path)?;
        let Some(expected) = self.content_digest(remote_path, size_hint).await else {
            log::debug!("[content-check] {local_path}: no usable hash, size alone decides");
            return self
                .download_with_size_hint(remote_path, local_path, size_hint, on_progress)
                .await;
        };
        let (first, rest) = multi_thread::share_progress(on_progress);
        let check = content_check::ContentCheck::expecting(Some(expected.clone()), local_path);
        let result = check
            .scope(self.download_with_size_hint(remote_path, local_path, size_hint, first))
            .await;
        let result = check.settle(result).await;
        if !check.differs() {
            return result;
        }
        self.retry_changed_download(remote_path, local_path, size_hint, rest, expected, result)
            .await
    }

    /// Only a digest mismatch reaches here. Keep the replacement policy identical
    /// whether the first digest came from a preflight or the response itself.
    async fn retry_changed_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        size_hint: Option<u64>,
        rest: Option<Box<dyn Fn(u64, u64) + Send>>,
        expected: content_check::ContentDigest,
        result: Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        seen_local::ensure_not_refused(local_path)?;
        let fresh = match self.content_digest(remote_path, size_hint).await {
            Some(fresh) if fresh != expected => fresh,
            _ => return result,
        };
        let (second, third) = multi_thread::share_progress(rest);
        self.expect_moved_source();
        let check = content_check::ContentCheck::expecting(Some(fresh.clone()), local_path);
        let again = check
            .scope(self.download_with_size_hint(remote_path, local_path, size_hint, second))
            .await;
        let again = check.settle(again).await;
        if !check.differs() {
            return again;
        }
        match self.content_digest(remote_path, size_hint).await {
            Some(latest) if latest != fresh => {
                log::warn!(
                    "[content-check] {local_path}: the source keeps changing, downloaded unchecked"
                );
                self.expect_moved_source();
                self.download_with_size_hint(remote_path, local_path, size_hint, third)
                    .await
            }
            _ => again,
        }
    }

    /// [`Self::resume_download`], with the whole file compared before it is
    /// published. A part that does not match is discarded by its writer, so the
    /// caller's next attempt starts over.
    async fn resume_download_checked(
        &mut self,
        remote_path: &str,
        local_path: &str,
        offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        seen_local::ensure_not_refused(local_path)?;
        let expected = self.content_digest(remote_path, None).await;
        let (first, rest) = multi_thread::share_progress(on_progress);
        let check = content_check::ContentCheck::expecting(expected.clone(), local_path);
        let result = check
            .scope(self.resume_download(remote_path, local_path, offset, first))
            .await;
        let result = check.settle(result).await;
        if !check.differs() {
            return result;
        }
        // A digest that moved is a replacement, as in `download_checked`: the part
        // is gone with the mismatch, and the new object is read from its start.
        let fresh = self.content_digest(remote_path, None).await;
        if fresh.is_none() || fresh == expected {
            return result;
        }
        self.expect_moved_source();
        self.download_checked(remote_path, local_path, None, rest)
            .await
    }

    /// The modification time for the file the last `download` wrote, when a
    /// refusal shows the listing's may describe another object: the provider's
    /// own (it refused its parallel path) or the caller's (`source_refused`).
    /// Taken once. `None` keeps the time the caller has: a plain download, or a
    /// protocol whose transfer carries no time.
    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        let _ = source_refused;
        None
    }

    /// Download a file to memory (returns bytes)
    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError>;

    /// Download a file to memory, refusing before the in-memory buffer would
    /// exceed `max_bytes`. Small-cap callers (the MCP/CLI `edit` tool caps at
    /// 10 MB) use this so a server that under-reports its size cannot force a
    /// full materialization up to the general 500 MB `download_to_bytes` limit.
    ///
    /// The default here is a safe fallback: it performs the full read and then
    /// enforces the cap. Streaming-capable providers (SFTP, HTTP) override it to
    /// stop reading as soon as the accumulated bytes would exceed `max_bytes`,
    /// so the oversized body is never fully held in memory.
    async fn download_to_bytes_capped(
        &mut self,
        remote_path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        let data = self.download_to_bytes(remote_path).await?;
        if data.len() as u64 > max_bytes {
            return Err(ProviderError::TransferFailed(format!(
                "Download exceeded the {:.0} MB cap.",
                max_bytes as f64 / 1_048_576.0,
            )));
        }
        Ok(data)
    }

    /// Upload a file from local path
    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError>;

    /// [`Self::upload`] for the second half of a copy, whose bytes the server
    /// already holds. A provider that stores the same content once answers an
    /// upload of it with the file it has: right for an upload, which a sync
    /// repeats, but no copy. It must fail here when `remote_path` is not there
    /// afterwards.
    async fn upload_copy(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if self.provider_type() != ProviderType::GooglePhotos {
            return self.upload(local_path, remote_path, on_progress).await;
        }
        // The library keeps one item per content, so only an album can get a
        // photo that is already there.
        if !remote_path.trim_matches('/').contains('/') {
            return Err(ProviderError::NotSupported(
                "Google Photos copies a photo only into an album, as in /Album/photo.jpg".into(),
            ));
        }
        // batchCreate can acknowledge an existing photo. Confirm that a
        // previously absent name actually appeared in the requested album.
        match self.stat(remote_path).await {
            Err(ProviderError::NotFound(_)) => {}
            Err(e) => return Err(e),
            Ok(_) => {
                return Err(ProviderError::NotSupported(
                    "Google Photos already has this destination".into(),
                ))
            }
        }
        self.upload(local_path, remote_path, on_progress).await?;
        match self.stat(remote_path).await {
            Ok(entry) if !entry.is_dir => Ok(()),
            Err(ProviderError::NotFound(_)) | Ok(_) => Err(ProviderError::TransferFailed(
                "Google Photos did not confirm the requested copy".into(),
            )),
            Err(e) => Err(e),
        }
    }

    /// Optional native multi-file operation. Defaults are unsupported: enabling
    /// a capability is a promise to return positional per-file outcomes and to
    /// stop owned wire work when the future is dropped. Never replay a partially
    /// completed bulk. An item the adapter cannot carry comes back as
    /// `NotAttempted`, and the caller runs its single-file path for it; `Err`
    /// means the whole call was refused before any item reached the wire.
    /// Adapters may expose completion-only progress if the external program
    /// has no trustworthy per-file streaming interface.
    fn supports_bulk_upload(&self) -> bool {
        false
    }

    fn supports_bulk_download(&self) -> bool {
        false
    }

    async fn upload_bulk(
        &mut self,
        _items: &[bulk::BulkTransferItem],
        _progress: Option<bulk::BulkProgress>,
    ) -> Result<Vec<bulk::BulkTransferOutcome>, ProviderError> {
        Err(ProviderError::NotSupported("bulk upload".to_string()))
    }

    async fn download_bulk(
        &mut self,
        _items: &[bulk::BulkTransferItem],
        _progress: Option<bulk::BulkProgress>,
    ) -> Result<Vec<bulk::BulkTransferOutcome>, ProviderError> {
        Err(ProviderError::NotSupported("bulk download".to_string()))
    }

    /// Whether the native bulk would carry `items` as one group in that
    /// direction rather than hand them back to the single-file path, which a
    /// single-lease bulk runs one file after another. Answered with the
    /// adapter's own admission, so the two cannot disagree; the default takes
    /// every group of a bulk-capable provider. The CLI asks before it gives up
    /// its independent workers ([`bulk::cli_bulk_pays`]).
    async fn bulk_admits(&mut self, _items: &[bulk::BulkTransferItem], _upload: bool) -> bool {
        true
    }

    /// Create a directory
    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError>;

    /// Whether uploads can atomically refuse an occupied destination.
    /// This is independent of stat/list completeness and immutable size checks.
    fn supports_upload_if_absent(&self) -> bool {
        false
    }

    /// Whether a direct upload was interrupted while its session finish request
    /// was already in flight, so callers can show reconciliation guidance
    /// instead of claiming the file did not finish.
    fn finish_was_in_flight(&self) -> bool {
        false
    }

    /// Forget the finish of the upload before. The caller of an upload that
    /// reads [`Self::finish_was_in_flight`] calls it first: an overlay reads and
    /// encrypts the file before its provider begins, and a Stop meanwhile must
    /// not be told that this upload may be stored.
    fn forget_finish(&mut self) {}

    /// Whether a multipart session must be left alone once
    /// `complete_multipart_upload` has been dispatched: the abort could undo a
    /// stored file (kDrive), or the file may be there already, and a plain
    /// `Cancelled` would deny it (S3). Default `false`: ordinary `Cancelled` and
    /// abort.
    fn abort_after_finish_is_unsafe(&self) -> bool {
        false
    }

    /// Install a flag that a provider with `abort_after_finish_is_unsafe() == true`
    /// flips to `true` only at the exact moment its finish HTTP request is about
    /// to be sent (after any request-limiter wait).
    fn set_finish_dispatch_signal(
        &mut self,
        _signal: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) {
    }

    /// Create a file without replacing an existing destination. No fallback
    /// to an ordinary upload is permitted when this operation is unsupported.
    async fn upload_if_absent(
        &mut self,
        _local_path: &str,
        _remote_path: &str,
        _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported(
            "Conditional create-only upload is unavailable".into(),
        ))
    }

    /// Delete a file
    async fn delete(&mut self, path: &str) -> Result<(), ProviderError>;

    /// Remove an empty directory. A directory that holds anything is refused
    /// with [`ProviderError::DirectoryNotEmpty`] and stays with its content;
    /// a directory is removed with its content only by [`Self::rmdir_recursive`].
    ///
    /// Before the 4.2.1 review most backends removed the directory whole
    /// here, so a caller that had listed it empty could still take along an
    /// object the listing left out, or one written in between. How each
    /// backend keeps the promise now (the round 2 audit of #979):
    ///
    /// | Backend | How `rmdir` refuses a directory that is not empty |
    /// |---|---|
    /// | FTP, FTPS | `RMD`, refused by the server; a reply that says "not empty" is `DirectoryNotEmpty`, a bare 550 stays a server error |
    /// | SFTP | `SSH_FXP_RMDIR`, refused by the server; a reply that says "not empty" is `DirectoryNotEmpty` |
    /// | Local, MTP mounted | `remove_dir`, refused by the operating system (`ENOTEMPTY`) |
    /// | MTP (WPD) | `Delete` with `PORTABLE_DEVICE_DELETE_NO_RECURSION`, refused by the device |
    /// | Box | `DELETE /folders/{id}?recursive=false`, refused with `folder_not_empty` |
    /// | pCloud | `deletefolder` (not `deletefolderrecursive`), refused with result 2006 |
    /// | Cloudinary | `DELETE /folders/{path}`, refused by the API |
    /// | S3 | lists the prefix and refuses when any object but the directory marker is under it; removes the marker only |
    /// | Azure Blob | lists the prefix and refuses when any blob but the markers is under it; removes the `<path>/` marker and the `hdi_isfolder` stub (`If-Match`) only |
    /// | Swift | lists the prefix and refuses; removes the pseudo-folder marker only |
    /// | Backblaze B2 | lists the prefix and refuses; hides the `.bzEmpty` placeholder only |
    /// | OneDrive | reads the folder (`childCount`) and refuses; deletes with `If-Match` on the eTag read |
    /// | Twake Drive | lists every page and refuses; then `DELETE /files/{id}` |
    /// | Google Drive, Dropbox, WebDAV, Filen, Drime, 4shared, FileLu, Jottacloud, kDrive, Koofr, Zoho WorkDrive, Yandex Disk, OpenDrive, Proton Drive, Internxt, ImageKit, MEGA (MEGAcmd and native), GitHub, GitLab, Immich | lists the directory ([`Self::refuse_non_empty_dir`]) and refuses; then the API's own delete, which takes the content along and so is sent only to a directory that listed empty |
    /// | AeroCrypt / rclone-crypt overlay | lists through the overlay and refuses; removes its own sentinels, then the inner backend's `rmdir` |
    /// | Compress overlay | the inner backend's `rmdir` |
    /// | Uploadcare, Google Photos, peer, vault | not supported or read only |
    ///
    /// Where the check is a listing, an object written between the listing
    /// and the delete goes with the directory: the API offers no delete that
    /// refuses on its own, and the window is one round trip.
    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError>;

    /// The listing check of [`Self::rmdir`] for a backend whose own delete
    /// takes a directory's content along: lists `path` and refuses it with
    /// [`ProviderError::DirectoryNotEmpty`] when the listing shows anything,
    /// dotfiles included. A listing that fails is that failure, with nothing
    /// removed. A non-authoritative empty listing cannot prove emptiness and
    /// is refused before the provider's recursive native delete.
    async fn refuse_non_empty_dir(&mut self, path: &str) -> Result<(), ProviderError> {
        let children = self.list(path).await?;
        if !children.is_empty() {
            return Err(directory_not_empty(path, children.len()));
        }
        if !self.listing_is_authoritative() {
            return Err(ProviderError::NotSupported(format!(
                "Cannot verify that {path} is empty: the listing can omit stored files; refusing non-recursive removal"
            )));
        }
        Ok(())
    }

    /// Delete a directory recursively (with all contents)
    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError>;

    /// Rename/move a file or directory.
    ///
    /// This is the verb behind the user's "rename", and it deliberately does
    /// NOT promise to replace an existing destination. On SFTP the server's
    /// refusal is the only thing standing between `mv a b` and the loss of a
    /// `b` that was already there, because no caller in this tree checks
    /// first: giving this method overwrite semantics would turn a visible
    /// error into a silent deletion. To put a file in place of another on
    /// purpose, use [`StorageProvider::replace`].
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError>;

    /// Put `from` in place of `to`, atomically where the backend can, whether
    /// or not `to` already exists.
    ///
    /// This is the verb behind "publish a staged temporary over the live
    /// file": the destination is expected to be there and replacing it is the
    /// whole point, which is exactly what makes it a different question from
    /// [`rename`]. Keeping the two apart is what lets the replace path gain
    /// overwrite semantics without every `mv` gaining them too.
    ///
    /// The default forwards to `rename`, which is what every caller did
    /// before this method existed. A backend whose rename refuses an occupied
    /// destination must override this, or every replace onto an existing
    /// file fails: SFTP, the copy-based backends (S3, B2, Swift, Azure,
    /// Cloudinary, OpenDrive), FTP, ImageKit, pCloud, Yandex Disk and the
    /// MTP folder overwrite in one server step, MEGAcmd and Jottacloud send
    /// their move without the look their rename makes, OneDrive replaces in
    /// the request that moves, Google Drive uploads the new content as a
    /// revision of the file there, and MEGA, Filen, FileLu, Dropbox, Koofr,
    /// Drime, kDrive and Dosya, which have neither, set the old item aside first
    /// (see [`set_aside_name`]), as WebDAV does, whose overwriting MOVE
    /// deletes the destination before it moves (RFC 4918 section 9.9.3). A
    /// backend with none of these keeps the default, whose refusal is the
    /// answer, and says so through [`StorageProvider::supports_atomic_replace`].
    ///
    /// A replace puts a file in place of a file or a folder in place of a
    /// folder. Across the two (see [`refuse_replace_across_types`]) it is
    /// refused with AlreadyExists before anything changes.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.rename(from, to).await
    }

    /// Whether [`replace`] can put one file in place of another without a
    /// moment in which neither is there.
    ///
    /// Ask this BEFORE staging a temporary, never after. A caller that
    /// uploads first and asks second has already left a file on the server,
    /// so an error that says "nothing was written" would be a lie, and
    /// [`ensure_atomic_replace`] exists to make asking first the easy path.
    ///
    /// The default answers `true`, which is the assumption every caller
    /// already made. It means "no known obstacle", not "verified": only a
    /// backend that has actually measured its own ground says otherwise:
    /// `SftpProvider`, which asks the server whether it offers
    /// `posix-rename@openssh.com`; the backends whose replace sets the old
    /// item aside (MEGA, Filen, FileLu, Dropbox, Koofr, Drime, kDrive, Dosya,
    /// WebDAV, see [`StorageProvider::replace_sets_aside`]); those whose move over a file is not
    /// documented as one step (MEGAcmd, Jottacloud); those with no replace
    /// at all, whose rename refuses a taken name or who have no rename (each
    /// says why on its own answer); and ImageKit and OpenDrive, which
    /// overwrite only across folders while every caller stages its temporary
    /// in the target's own folder.
    ///
    /// [`replace`]: StorageProvider::replace
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(true)
    }

    /// What [`transfer_capabilities`] reports as `atomic_rename`: what this
    /// provider has established about an atomic [`replace`] without asking
    /// the server again. The default is its type's declaration,
    /// [`atomic_replace_baseline`]; a provider whose answer depends on its
    /// own state says so here (SFTP from what the server advertised). It
    /// must never claim more than [`supports_atomic_replace`] answers, and
    /// may claim less: that answer can mean "no known obstacle", this one
    /// only what is established.
    ///
    /// [`transfer_capabilities`]: StorageProvider::transfer_capabilities
    /// [`replace`]: StorageProvider::replace
    /// [`supports_atomic_replace`]: StorageProvider::supports_atomic_replace
    /// [`atomic_replace_baseline`]: crate::transfer_dag::capabilities::atomic_replace_baseline
    fn atomic_replace_capability(&self) -> crate::transfer_dag::Capability {
        crate::transfer_dag::capabilities::atomic_replace_baseline(self.provider_type())
    }

    /// Wait until a file this session just uploaded can be read back, and
    /// return how long that took, or `None` when there was nothing to wait
    /// for. A server that writes uploads back to its own storage after a
    /// delay (Filen Desktop's `rclone serve s3`) answers 404 for a few
    /// seconds; a benchmark calls this before it starts the download clock,
    /// so the wait is reported apart and not counted as download time. The
    /// download itself still waits on its own, so skipping this call loses
    /// only the split, never the file.
    async fn wait_until_readable(
        &mut self,
        _path: &str,
    ) -> Result<Option<std::time::Duration>, ProviderError> {
        Ok(None)
    }

    /// Prepare a file source before move-related metadata/existence checks.
    /// A write-back bridge may still be publishing an acknowledged upload.
    /// Ordinary providers do nothing. A missing file also returns promptly;
    /// directory prefixes must not be passed here. Dropping the future
    /// cancels the preparation without starting the move.
    async fn prepare_file_move(&mut self, _path: &str) -> Result<(), ProviderError> {
        Ok(())
    }

    /// A caveat a benchmark or speed test prints next to its figures, once
    /// per run, when they do not measure what the profile's name suggests.
    /// `None` for an ordinary server.
    fn measurement_note(&self) -> Option<&'static str> {
        None
    }

    /// A sentence for a provider that keeps deleted items in a trash which
    /// [`Self::delete_permanent`] cannot purge yet. Without it, the
    /// `Ok(false)` of `delete_permanent` reads as "no trash", and a benchmark
    /// or a cleanup would leave its folders in the trash without a word.
    /// `None` when deletes are final or the purge is implemented.
    fn trash_left_unpurged(&self) -> Option<&'static str> {
        None
    }

    /// Whether [`Self::delete_permanent`] removes a LIVE path itself (it
    /// trashes the item and purges exactly that one, as Proton's CLI does by
    /// node UID), rather than looking for an item a `delete()` already sent
    /// to the trash. A cleanup then calls it in place of the delete: after a
    /// delete the path is gone, the purge finds nothing and answers
    /// `Ok(false)`, and the item stays in the trash.
    fn purges_live_path(&self) -> bool {
        false
    }

    /// Whether [`Self::rmdir`] is refused by the server itself, at the moment
    /// of removal, for a directory that holds anything (FTP `RMD`, SFTP
    /// `SSH_FXP_RMDIR`), and the removal is final, with no trash. A caller
    /// may then remove an empty folder it made even where another client can
    /// write: what arrives after a listing makes the removal fail instead of
    /// going with it, and nothing is left in a trash to purge. `false` for a
    /// backend that lists and then deletes (see the table of
    /// [`Self::rmdir`]), that keeps a trash, or that is an overlay.
    fn rmdir_is_final_and_empty_only(&self) -> bool {
        false
    }

    /// Whether [`replace`] puts a file over an existing one by setting the
    /// previous item aside first: it is renamed to [`set_aside_name`], the
    /// new one moves into its place, and only then is the old one deleted.
    /// The name is empty between the first two steps, so these backends
    /// answer `false` to [`StorageProvider::supports_atomic_replace`], but
    /// their replace does put a file over another and loses neither.
    ///
    /// This is the question behind the edit opt-in (`--allow-non-atomic`,
    /// `allow_non_atomic`), asked through [`ensure_edit_can_replace`] BEFORE
    /// anything is staged. A backend whose replace is its rename, which
    /// refuses a taken name, keeps the default `false`: there the opt-in
    /// would upload a temporary that the replace then refuses to publish.
    ///
    /// `true` on MEGA through the native API, Filen, FileLu, Dropbox, Koofr,
    /// Drime, kDrive, Dosya and WebDAV (not on a single-file WebDAV profile). Not on
    /// MEGAcmd or Jottacloud: their replace is a server move over the file
    /// whose atomicity is not documented, not a set-aside. The overlays
    /// (crypt, compress) forward the inner answer. Onto a free name the
    /// replace of every one of them is its rename, which is what lets
    /// [`ensure_atomic_replace`] and [`ensure_marker_replace`] pass a publish
    /// where nothing is yet.
    ///
    /// [`replace`]: StorageProvider::replace
    fn replace_sets_aside(&self) -> bool {
        false
    }

    /// Whether the address this provider connected to serves one file and
    /// no folder (a WebDAV bridge of a single file). Known after `connect`;
    /// false for every provider that has no such mode. The MCP sync preview
    /// records it: `/item` serving a file and `/item/` serving a folder are
    /// two trees.
    fn serves_single_file(&self) -> bool {
        false
    }

    /// Get file/directory info
    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError>;

    /// Get file size
    async fn size(&mut self, path: &str) -> Result<u64, ProviderError>;

    /// Check if path exists
    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError>;

    /// Keep connection alive (send heartbeat/noop)
    async fn keep_alive(&mut self) -> Result<(), ProviderError>;

    /// Get server/service info
    async fn server_info(&mut self) -> Result<String, ProviderError>;

    // Optional capabilities - providers can override these

    /// Whether a successful directory listing is an authoritative statement
    /// that every stored child was returned.
    ///
    /// Sync may use absence from an authoritative source listing to delete an
    /// orphan on the other side. Providers whose upstream listing can omit
    /// successfully stored objects must return `false`; uploads and ordinary
    /// browsing remain available, but a remote-to-local delete pass must fail
    /// closed.
    fn listing_is_authoritative(&self) -> bool {
        true
    }

    /// The shortest time this backend asks to leave between two full
    /// recursive scans of a synced folder, `None` when it asks for none.
    ///
    /// AeroCloud's scheduler runs a pair's full scan at the larger of the
    /// user's interval and this floor; local changes between two scans travel
    /// one path at a time, without a listing. A backend whose terms rule out
    /// frequent recursive traversals declares its floor here. An overlay
    /// forwards its inner provider's, so a crypt or compress layer cannot hide
    /// it.
    fn min_full_scan_interval(&self) -> Option<std::time::Duration> {
        None
    }

    /// Hard-delete a path bypassing the provider's recycle bin.
    ///
    /// `delete()` on consumer-cloud providers (Google Drive, Dropbox, OneDrive,
    /// Box, MEGA, Yandex, FileLu, Internxt, kDrive, Zoho WorkDrive, pCloud,
    /// Jottacloud, OpenDrive, Backblaze B2 with versioning) is a soft delete:
    /// the item ends up in the provider's trash and still consumes quota.
    ///
    /// Implementations should override this to perform the actual purge so
    /// trash does not silently fill up during long-running benchmarks or sync
    /// operations. The path is the same one passed to `delete()`; ID-based
    /// providers must resolve it via their trash listing.
    ///
    /// Returns:
    /// - `Ok(true)` when a real purge was performed.
    /// - `Ok(false)` when the provider has no trash concept (FTP, FTPS, SFTP,
    ///   most WebDAV, plain S3) and the call was a no-op. This is the safe
    ///   default for unmigrated providers.
    /// - `Err(_)` only when the provider has trash but the purge call failed.
    async fn delete_permanent(&mut self, _path: &str) -> Result<bool, ProviderError> {
        Ok(false)
    }

    /// Capture stable trash identities for live paths before they are deleted.
    /// The default preserves path-based purges and performs no remote calls.
    async fn capture_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        paths.iter().map(|_| Ok(None)).collect()
    }

    /// Verify a post-delete purge with an identity captured before deletion.
    /// Name-addressed trash implementations must require both the name and the
    /// identity to match. Providers without identity support retain their
    /// path-based behavior.
    async fn delete_permanent_with_identity(
        &mut self,
        path: &str,
        _identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        self.delete_permanent(path).await
    }

    /// Whether [`Self::capture_dir_trash_identities`] names a directory that
    /// is there by an identity of its own (a Google Drive folder id, a
    /// Nextcloud file id), so that its `None` means no directory is at the
    /// path. `false`, the default, for a backend whose `None` says only that
    /// it records no identity.
    fn records_dir_identities(&self) -> bool {
        false
    }

    /// [`Self::capture_trash_identities`] for paths the caller knows are
    /// directories. A backend names a file and a directory of the same path
    /// alike, so the default is that call; an overlay whose on-wire name of a
    /// directory differs from a file's (rclone-crypt `off` with a suffix)
    /// captures the directory's, never the file's.
    async fn capture_dir_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        self.capture_trash_identities(paths).await
    }

    /// [`Self::delete_permanent_with_identity`] for a path the caller knows
    /// is a directory: it purges that directory and never a file of the same
    /// name, which [`Self::delete_permanent`] behind an overlay tries first.
    async fn delete_permanent_dir_with_identity(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        self.delete_permanent_with_identity(path, identity).await
    }

    /// [`Self::rmdir`], or [`Self::rmdir_recursive`] when `recursive`, of
    /// the directory `path` only while it is still the one `identity` names,
    /// an identity [`Self::capture_dir_trash_identities`] returned for it
    /// before. A path that holds another directory by then (another client
    /// removed this one and made one of the name) is `NotFound`, and nothing
    /// is removed. With no identity, the plain removal. The default reads the
    /// identity again just before the plain removal; a backend that removes
    /// by its own id overrides it, so the check and the removal take one id
    /// (CodeRabbit on #1745).
    async fn rmdir_with_identity(
        &mut self,
        path: &str,
        recursive: bool,
        identity: Option<&str>,
    ) -> Result<(), ProviderError> {
        if let Some(identity) = identity {
            let now = self.capture_dir_trash_identities(&[path.to_string()]).await;
            still_the_captured_folder(now, path, identity)?;
        }
        if recursive {
            self.rmdir_recursive(path).await
        } else {
            self.rmdir(path).await
        }
    }

    /// Check if provider supports chmod
    fn supports_chmod(&self) -> bool {
        false
    }

    /// Change file permissions (Unix-style)
    async fn chmod(&mut self, _path: &str, _mode: u32) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("chmod".to_string()))
    }

    /// Check if provider supports symlinks
    fn supports_symlinks(&self) -> bool {
        false
    }

    /// Check if provider supports server-side copy
    fn supports_server_copy(&self) -> bool {
        false
    }

    /// Capability gate for the DAG shaped-graph `ServerSideCopy` node.
    ///
    /// Default delegates to `supports_server_copy()` so all existing
    /// provider overrides keep advertising the capability without
    /// duplication. New code (capability builder, runner dispatch) should
    /// reach for `supports_server_side_copy` because it matches the
    /// `TransferCapabilities::server_side_copy` slot one-to-one.
    fn supports_server_side_copy(&self) -> bool {
        self.supports_server_copy()
    }

    /// Copy file on server side (without download/upload)
    async fn server_copy(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("server_copy".to_string()))
    }

    // Multipart upload + server-side copy (DAG shaped-graph wiring).
    //
    // These methods carry the upload of a single object as a series of
    // independent parts that the shaped-graph runner can dispatch in
    // parallel. The default implementations return `NotSupported`; providers
    // that have a native multipart API (S3, B2) and a native copy primitive
    // (S3, B2, WebDAV, ImageKit, GDrive, Dropbox, OneDrive, ...) override
    // them. Runner code must guard each call with the matching capability
    // (`multipart_upload` / `server_side_copy`) before dispatch.

    /// Begin a multipart upload session for `remote_path`.
    ///
    /// `total_size` and `content_type` are passed in so backends that need
    /// to declare them upfront (S3 sets Content-Type on initiation; B2
    /// validates the file_info hash later) can do so without a second
    /// round trip. `local_source_path` is the on-disk source file the
    /// runner is uploading, threaded through for backends whose commit
    /// step requires a whole-file checksum (Box's `Digest: sha=...` on
    /// `/upload_sessions/<id>/commit`) so the provider can stream the
    /// file once at commit time. Backends that do not need it ignore it.
    ///
    /// Returns an opaque `MultipartHandle` that callers must thread
    /// through subsequent `upload_part` / `complete_multipart_upload` /
    /// `abort_multipart_upload` calls.
    async fn begin_multipart_upload(
        &mut self,
        _remote_path: &str,
        _total_size: u64,
        _content_type: Option<&str>,
        _local_source_path: Option<&str>,
    ) -> Result<MultipartHandle, ProviderError> {
        Err(ProviderError::NotSupported(
            "begin_multipart_upload".to_string(),
        ))
    }

    /// Upload a single part of a multipart session.
    ///
    /// `part_number` is 1-based to match the S3 contract that B2/WebDAV/Azure
    /// all happen to follow. `data` is the raw bytes for this part; the
    /// runner is responsible for slicing the source file into chunks of the
    /// provider's preferred size (`TransferOptimizationHints::multipart_part_size`).
    /// Returns an `UploadedPart` receipt that must be passed to
    /// `complete_multipart_upload` in part-number order.
    async fn upload_part(
        &mut self,
        _handle: &MultipartHandle,
        _part_number: u32,
        _data: Vec<u8>,
    ) -> Result<UploadedPart, ProviderError> {
        Err(ProviderError::NotSupported("upload_part".to_string()))
    }

    /// Upload one part from a [`PartBody`] (DAG-P2-05).
    ///
    /// The runner hands part data as a `PartBody` so providers that can honestly
    /// stream a bounded window (single-`send` PUT/POST with a known length) avoid
    /// keeping the whole part in memory. The default materializes the body and
    /// delegates to [`upload_part`](StorageProvider::upload_part), so providers
    /// that must own the whole part to hash/encrypt/sign it (or that have not
    /// been migrated) keep their behaviour byte for byte. Streaming providers
    /// override this and return `true` from
    /// [`multipart_streams_part_body`](StorageProvider::multipart_streams_part_body).
    async fn upload_part_body(
        &mut self,
        handle: &MultipartHandle,
        part_number: u32,
        body: crate::transfer_multipart::PartBody,
    ) -> Result<UploadedPart, ProviderError> {
        let data = body.into_owned_bytes().await?;
        self.upload_part(handle, part_number, data).await
    }

    /// Whether [`upload_part_body`](StorageProvider::upload_part_body) streams a
    /// `PartBody::DiskSlice` without holding the whole part in memory. When
    /// `true`, the runner reserves only a bounded streaming window of
    /// `buffer_bytes` per part instead of the full part size.
    fn multipart_streams_part_body(&self) -> bool {
        false
    }

    /// Finalize a multipart upload by submitting the ordered list of parts.
    ///
    /// The `handle` is consumed because the session is no longer valid after
    /// the call (success or failure). `parts` must be sorted by
    /// `part_number` ascending; backends may enforce this and the runner
    /// guarantees it by collecting receipts in DAG topological order.
    async fn complete_multipart_upload(
        &mut self,
        _handle: MultipartHandle,
        _parts: Vec<UploadedPart>,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported(
            "complete_multipart_upload".to_string(),
        ))
    }

    /// Abort a multipart upload session, releasing any provider-side state.
    ///
    /// Called by the runner when one of the `upload_part` nodes fails and
    /// the DAG decides not to retry the whole upload. Best-effort: backends
    /// that cannot abort (or where abort is implicit on TTL) may return
    /// `Ok(())`.
    async fn abort_multipart_upload(
        &mut self,
        _handle: MultipartHandle,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported(
            "abort_multipart_upload".to_string(),
        ))
    }

    /// Copy an object on the server side without touching the network round
    /// trip through the local host.
    ///
    /// Default delegates to the legacy `server_copy` method so all existing
    /// provider overrides (Azure, Box, Dropbox, FileLu, Google Drive,
    /// ImageKit, kDrive, Koofr, MEGA, OneDrive, pCloud, S3, Swift, WebDAV,
    /// Yandex Disk, Zoho WorkDrive, drime_cloud) keep working untouched.
    /// New code, runner wiring, and capability checks should reach for
    /// `server_side_copy` because it matches the
    /// `TransferCapabilities::server_side_copy` slot.
    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.server_copy(from, to).await
    }

    /// [`Self::server_side_copy`] that reports its progress to `observer`
    /// and stops between objects when `observer` asks it to, with
    /// [`ProviderError::Cancelled`].
    ///
    /// The default runs the copy as one opaque operation and reports nothing:
    /// right for a provider whose copy is one server request (WebDAV `COPY`,
    /// Dropbox `copy_v2`). A provider that copies a folder object by object in
    /// our code overrides it (S3).
    async fn server_side_copy_observed(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        // A Stop pressed while the copy waited (its preflight, a job slot,
        // the provider lock) ends it before the one request is sent.
        if observer.should_stop() {
            return Err(ProviderError::Cancelled);
        }
        self.server_side_copy(from, to).await
    }

    /// The values this session sent its server that a diagnostic must not
    /// show: a path can hold any text, one of them included. `None` when one
    /// of them is no longer known, so no text can be checked for it. Read once
    /// when a copy starts, for the messages composed outside the provider.
    fn session_values(&self) -> Option<Vec<String>> {
        Some(Vec::new())
    }

    /// [`Self::server_side_copy_observed`] up to the point where only a job
    /// the server accepted is left to wait for: that job is returned, for the
    /// caller to wait on without holding this provider. `None` means the copy
    /// is complete.
    ///
    /// The default runs the whole copy. A provider whose copy goes on after
    /// the server's answer overrides it (OneDrive, Azure).
    async fn start_server_side_copy(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn ServerCopyObserver,
    ) -> Result<Option<Box<dyn ServerCopyJob>>, ProviderError> {
        self.server_side_copy_observed(from, to, observer).await?;
        Ok(None)
    }

    /// Check if provider supports share links
    fn supports_share_links(&self) -> bool {
        false
    }

    /// Advertise which share link options this provider supports
    fn share_link_capabilities(&self) -> ShareLinkCapabilities {
        ShareLinkCapabilities::default()
    }

    /// Generate a share link for a file
    async fn create_share_link(
        &mut self,
        _path: &str,
        _options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        Err(ProviderError::NotSupported("share_link".to_string()))
    }

    /// Check if provider supports importing from public links
    fn supports_import_link(&self) -> bool {
        false
    }

    /// Import a file/folder from a public link into the account
    async fn import_link(&mut self, _link: &str, _dest: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("import_link".to_string()))
    }

    /// Remove a previously created share/export link
    async fn remove_share_link(&mut self, _path: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("remove_share_link".to_string()))
    }

    /// Remove one of the links `list_share_links` returned for `path`, by the
    /// `id` it carried. A provider that keeps a single link per item has
    /// nothing to choose between and removes that one, which is the default;
    /// a provider that can hold several links on one item overrides this so
    /// that revoking one link does not remove another.
    async fn remove_share_link_by_id(
        &mut self,
        path: &str,
        _link_id: &str,
    ) -> Result<(), ProviderError> {
        self.remove_share_link(path).await
    }

    /// List existing share links for a file or folder.
    /// Returns all active share links for the given path.
    async fn list_share_links(&mut self, _path: &str) -> Result<Vec<ShareLinkInfo>, ProviderError> {
        Err(ProviderError::NotSupported("list_share_links".to_string()))
    }

    /// Get storage quota information (used/total/free)
    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        Err(ProviderError::NotSupported("storage_info".to_string()))
    }

    /// Get disk usage for a specific path in bytes
    async fn disk_usage(&mut self, _path: &str) -> Result<u64, ProviderError> {
        Err(ProviderError::NotSupported("disk_usage".to_string()))
    }

    /// Check if provider supports remote search
    fn supports_find(&self) -> bool {
        false
    }

    /// Search for files matching a pattern under the given path
    async fn find(
        &mut self,
        _path: &str,
        _pattern: &str,
    ) -> Result<Vec<RemoteEntry>, ProviderError> {
        Err(ProviderError::NotSupported("find".to_string()))
    }

    /// Set transfer speed limits (in KB/s, 0 = unlimited)
    async fn set_speed_limit(
        &mut self,
        _upload_kb: u64,
        _download_kb: u64,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("set_speed_limit".to_string()))
    }

    /// Get current transfer speed limits (upload_kb, download_kb) in KB/s
    async fn get_speed_limit(&mut self) -> Result<(u64, u64), ProviderError> {
        Err(ProviderError::NotSupported("get_speed_limit".to_string()))
    }

    /// Whether this provider can resume an interrupted transfer at all, which
    /// is the gate the CLI's `--partial` consults before calling
    /// [`Self::resume_upload`] or the resumable download path.
    ///
    /// The name of a wire command used to sit in this line, `REST`, which is
    /// FTP's. It has not described the meaning for a long time: nineteen
    /// providers that never speak FTP answer true here, over HTTP ranges,
    /// multipart uploads and SFTP offsets. The stale wording is worth
    /// recording rather than just deleting, because it is what made an
    /// omission invisible: a provider author reading "REST command" has no
    /// reason to think the question is being asked of them.
    fn supports_resume(&self) -> bool {
        false
    }

    /// Whether this provider can resume an interrupted upload by appending
    /// bytes from a given offset (the GUI "Resume" action on the overwrite
    /// dialog). Kept deliberately separate from the DAG `transfer_capabilities`
    /// hints so enabling append-resume never reshapes DAG upload planning.
    /// Default false; only providers with a real append path (SFTP, FTP and
    /// the local folder) override it. Answering true only says the wire can
    /// append: every caller that resumes must still prove the remote partial
    /// is this upload's own bytes (`upload_resume::plan_upload`), because a
    /// size check alone appends the local tail to whatever shorter file
    /// happens to sit at the destination. Crypt overlay providers MUST leave
    /// it false: a partial ciphertext is not byte-resumable (per-file nonce /
    /// AEAD framing), so a crypt-bound resume falls back to a full re-encrypt
    /// instead. OneDrive also stays false: its `resume_upload` opens a NEW
    /// session at a middle offset and must never receive one from an
    /// unproven source.
    fn supports_resume_upload_append(&self) -> bool {
        false
    }

    /// The exact storage an append would write to, for the record that proves
    /// the partial at `remote_path` is this upload's own. Unlike [`Self::endpoint_identity`],
    /// a key for sharing a transfer budget that folds case and leaves the port
    /// out, two different targets must never answer the same here: the host
    /// with its port, the account as the server reads it, a local folder by
    /// its real root and the volume the file is on. `None` (the default) means it cannot be told, and the
    /// upload goes whole. Every provider that can append overrides it.
    fn resume_target(&self, _remote_path: &str) -> Option<crate::transfer_dag::EndpointIdentity> {
        None
    }

    /// Lock-only destination for local storage without durable volume identity.
    fn local_upload_lock_path(&self, _path: &str) -> Option<String> {
        None
    }

    /// Resume a download from a given byte offset
    async fn resume_download(
        &mut self,
        _remote_path: &str,
        _local_path: &str,
        _offset: u64,
        _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("resume_download".to_string()))
    }

    /// Append `source` from `offset` on to a remote file that holds exactly
    /// `offset` bytes. The caller proved that offset, so any other length
    /// found here is an error before a byte is written, never a reason to
    /// write somewhere else or to send the whole file: that is the caller's
    /// decision. `source` is the open file the caller checked, not a path
    /// another file can take meanwhile. Every provider that answers
    /// [`Self::supports_resume_upload_append`] with true implements it.
    async fn append_tail(
        &mut self,
        _source: std::fs::File,
        _remote_path: &str,
        _offset: u64,
        _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("append_tail".to_string()))
    }

    /// Resume an upload from a given byte offset: [`Self::append_tail`] of the
    /// file at `local_path`, where there is one.
    async fn resume_upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        if !self.supports_resume_upload_append() {
            return Err(ProviderError::NotSupported("resume_upload".to_string()));
        }
        let source = std::fs::File::open(local_path).map_err(ProviderError::IoError)?;
        self.append_tail(source, remote_path, offset, on_progress)
            .await
    }

    /// Whether [`Self::delete_version`] removes a single version here: the
    /// dialog offers Purge only then, as every other provider refuses it.
    fn supports_version_delete(&self) -> bool {
        false
    }

    /// Whether [`Self::restore_version`] restores a version here: the dialog
    /// offers Restore only then. A provider that lists versions but cannot
    /// bind a restore to the file it was meant for refuses it.
    fn supports_version_restore(&self) -> bool {
        self.supports_versions()
    }

    /// Check if provider supports file versions
    fn supports_versions(&self) -> bool {
        false
    }

    /// List versions of a file
    async fn list_versions(&mut self, _path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        Err(ProviderError::NotSupported("list_versions".to_string()))
    }

    /// List every version AND delete marker under a prefix (powers the trash browse).
    ///
    /// When `include_noncurrent` is false, emit only delete markers and the
    /// latest version of each key; when true, emit all non-current versions too.
    async fn list_object_versions(
        &mut self,
        _prefix: &str,
        _include_noncurrent: bool,
    ) -> Result<Vec<TrashEntry>, ProviderError> {
        Err(ProviderError::NotSupported(
            "list_object_versions".to_string(),
        ))
    }

    /// Download a specific version of a file
    async fn download_version(
        &mut self,
        _path: &str,
        _version_id: &str,
        _local_path: &str,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("download_version".to_string()))
    }

    /// Restore a file to a specific version. The current version (row 0 of
    /// `list_versions`) is the file itself: its restore is refused with
    /// `NotSupported` before any restore request is sent (the versions are
    /// still listed to tell which row is current).
    async fn restore_version(
        &mut self,
        _path: &str,
        _version_id: &str,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("restore_version".to_string()))
    }

    /// Permanently delete a single version or delete marker (hard-delete).
    async fn delete_version(
        &mut self,
        _path: &str,
        _version_id: &str,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("delete_version".to_string()))
    }

    /// Empty the trash under `prefix`: enumerate every version and delete marker
    /// via [`list_object_versions`](Self::list_object_versions) and hard-delete
    /// each one. Returns `(count, bytes)` of what was (or, with `dry_run`, would
    /// be) purged.
    ///
    /// The default implementation loops [`delete_version`](Self::delete_version)
    /// one object at a time; a provider with a batch delete API (S3) overrides
    /// this to purge in chunks. `dry_run` only enumerates and totals, deleting
    /// nothing. Irreversible when `dry_run` is false.
    async fn empty_object_versions(
        &mut self,
        prefix: &str,
        include_noncurrent: bool,
        dry_run: bool,
    ) -> Result<(u64, u64), ProviderError> {
        let entries = self
            .list_object_versions(prefix, include_noncurrent)
            .await?;
        let count = entries.len() as u64;
        let bytes: u64 = entries.iter().map(|e| e.size).sum();
        if !dry_run {
            for entry in &entries {
                self.delete_version(&entry.key, &entry.version_id).await?;
            }
        }
        Ok((count, bytes))
    }

    /// Check if provider supports file locking
    fn supports_locking(&self) -> bool {
        false
    }

    /// Lock a file
    async fn lock_file(&mut self, _path: &str, _timeout: u64) -> Result<LockInfo, ProviderError> {
        Err(ProviderError::NotSupported("lock_file".to_string()))
    }

    /// Unlock a file
    async fn unlock_file(&mut self, _path: &str, _lock_token: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("unlock_file".to_string()))
    }

    /// Check if provider supports thumbnails
    fn supports_thumbnails(&self) -> bool {
        false
    }

    /// Get a thumbnail URL or base64-encoded data for a file
    async fn get_thumbnail(&mut self, _path: &str) -> Result<String, ProviderError> {
        Err(ProviderError::NotSupported("get_thumbnail".to_string()))
    }

    /// Check if provider supports advanced sharing (per-user permissions)
    fn supports_permissions(&self) -> bool {
        false
    }

    /// List current permissions/shares on a file
    async fn list_permissions(
        &mut self,
        _path: &str,
    ) -> Result<Vec<SharePermission>, ProviderError> {
        Err(ProviderError::NotSupported("list_permissions".to_string()))
    }

    /// Add a permission/share to a file
    async fn add_permission(
        &mut self,
        _path: &str,
        _permission: &SharePermission,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("add_permission".to_string()))
    }

    /// Remove a permission/share from a file
    async fn remove_permission(&mut self, _path: &str, _target: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("remove_permission".to_string()))
    }

    /// Whether this provider supports file checksums
    fn supports_checksum(&self) -> bool {
        false
    }

    /// How finely the modification times this backend lists can be compared,
    /// `None` when they cannot be compared at all. The sync reads it through
    /// [`crate::sync_core::mtime::ModifyWindow::resolve`]: the window is the
    /// coarser of this and 2 s, and `None` compares by size only. The default
    /// is the backend's declared value ([`declared_mtime_precision`]); a
    /// provider whose answer depends on the session (FTP with or without
    /// MLSD) overrides it, and an overlay forwards its inner provider's.
    fn mtime_precision(&self) -> Option<std::time::Duration> {
        declared_mtime_precision(self.provider_type())
    }

    /// Whether `size`/`stat` report the EXACT logical (plaintext) size. True for
    /// every normal provider. A crypt overlay whose size mapping is deferred
    /// (legacy AeroCrypt v1/v2) returns false so size-based sync comparison is
    /// skipped for it: the local plaintext size never equals the on-wire
    /// ciphertext size, so comparing them would flag every unchanged file as
    /// different and churn every cycle. Such a provider is compared on timestamp
    /// + the AEAD tag instead. rclone-crypt and AeroCrypt v3 report exact sizes
    /// (deterministic overhead map) and keep this true.
    fn reports_exact_size(&self) -> bool {
        true
    }

    /// Get checksum(s) for a file. Returns HashMap with algorithm → hex digest.
    ///
    /// The digests are of the PLAINTEXT and are safe to compare against a
    /// local hash of the same file, which is what the sync engine does. A
    /// provider that cannot promise that (a crypt overlay) leaves this
    /// unsupported and answers [`stored_checksum`](Self::stored_checksum)
    /// instead.
    async fn checksum(&mut self, _path: &str) -> Result<HashMap<String, String>, ProviderError> {
        Err(ProviderError::NotSupported("checksum".to_string()))
    }

    /// [`checksum`](Self::checksum) for a caller that wants one algorithm,
    /// named by its canonical key (`md5`, `sha1`, `sha256`, ...).
    ///
    /// A backend that answers from digests it already stores returns what it
    /// has, so the default ignores the hint and the caller looks its key up in
    /// the map. A backend that computes the digest on request and lets the
    /// client choose the algorithm overrides it: FTP selects it with
    /// `OPTS HASH` before `HASH`, and would otherwise hash with whatever the
    /// server has selected.
    async fn checksum_for(
        &mut self,
        path: &str,
        _algorithm: &str,
    ) -> Result<HashMap<String, String>, ProviderError> {
        self.checksum(path).await
    }

    /// Which digests this backend can produce without downloading the file.
    ///
    /// Describes the backend for a surface that has to decide what to offer;
    /// it drives no transfer or comparison decision, so a provider can report
    /// a capability here (a crypt overlay reporting ciphertext digests)
    /// without that leaking into sync, which keeps reading
    /// [`supports_checksum`](Self::supports_checksum).
    ///
    /// The default reads the shared matrix keyed by
    /// [`provider_type`](Self::provider_type), so a backend's stance lives in
    /// one exhaustively-matched table rather than scattered across impls.
    /// Only backends whose answer is genuinely per-connection override it:
    /// FTP narrows it to what `FEAT` advertised, SFTP to whether the SSH
    /// session is up, and the crypt overlay wraps the inner backend's.
    ///
    /// `path` is taken because under a crypt overlay the answer really does
    /// vary by path: a file inside the Overlays Path is stored encrypted and
    /// its digest covers ciphertext, while a file outside it is stored as-is
    /// and its digest is an ordinary plaintext one. Every other backend
    /// ignores the argument.
    fn checksum_capability(&self, _path: &str) -> ChecksumCapability {
        checksum_matrix::capability(self.provider_type())
    }

    /// Digests of the bytes AS STORED on the server.
    ///
    /// Identical to [`checksum`](Self::checksum) for every ordinary backend,
    /// where stored bytes and plaintext are the same thing. A crypt overlay
    /// overrides it to return the inner backend's digest of the ciphertext,
    /// which is a real answer to "did the stored object change" and a wrong
    /// answer to "does this match my local file"; the caller is told which it
    /// is by [`ChecksumCapability::ciphertext`] and must label it.
    async fn stored_checksum(
        &mut self,
        path: &str,
    ) -> Result<HashMap<String, String>, ProviderError> {
        self.checksum(path).await
    }

    /// [`stored_checksum`](Self::stored_checksum) with the algorithm hint of
    /// [`checksum_for`](Self::checksum_for). A wrapper that overrides
    /// `stored_checksum` overrides this too, or the hint stops at the wrapper.
    async fn stored_checksum_for(
        &mut self,
        path: &str,
        algorithm: &str,
    ) -> Result<HashMap<String, String>, ProviderError> {
        self.checksum_for(path, algorithm).await
    }

    /// Whether this provider supports remote/URL upload (server fetches a URL)
    fn supports_remote_upload(&self) -> bool {
        false
    }

    /// Tell the server to download a file from a URL into the given path
    async fn remote_upload(&mut self, _url: &str, _dest_path: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported("remote_upload".to_string()))
    }

    /// Whether this provider supports change tracking (delta sync)
    fn supports_change_tracking(&self) -> bool {
        false
    }

    /// Get a start page token for change tracking
    async fn get_change_token(&mut self) -> Result<String, ProviderError> {
        Err(ProviderError::NotSupported("get_change_token".to_string()))
    }

    /// List changes since the given page token, returns (changes, new_token)
    async fn list_changes(
        &mut self,
        _page_token: &str,
    ) -> Result<(Vec<ChangeEntry>, String), ProviderError> {
        Err(ProviderError::NotSupported("list_changes".to_string()))
    }

    /// Get transfer optimization hints for this provider
    fn transfer_optimization_hints(&self) -> TransferOptimizationHints {
        TransferOptimizationHints::default()
    }

    /// Scheduler-facing provider executor model.
    ///
    /// Defaults to a single locked session. Override only when this provider can
    /// create independent transfer workers via `clone_for_transfer()`.
    fn transfer_executor_kind(&self) -> ProviderTransferExecutorKind {
        ProviderTransferExecutorKind::LockedSingle
    }

    /// Maximum file-level leases for the provider executor when clone-backed.
    fn transfer_executor_max_sessions(&self) -> u16 {
        1
    }

    /// Create an independent transfer worker for clone-backed provider DAG execution.
    fn clone_for_transfer(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        Err(ProviderError::NotSupported(
            "clone_for_transfer".to_string(),
        ))
    }

    /// Whether a `clone_for_transfer` worker can serve several sequential
    /// transfers over ONE warm connection, so the shared transfer executor may
    /// park it in a reuse pool after a file and hand it to the next file
    /// instead of re-dialling (PD-FTP-2, the connection-reuse rclone amortises).
    ///
    /// Default `false`: the conservative per-file re-dial, unchanged for every
    /// transport that does not override this (SFTP, HTTP clone pools). FTP opts
    /// in because `download`/`upload` are safe to call repeatedly on one
    /// connected provider (`ensure_connected` is a no-op when connected and each
    /// call is a self-contained SIZE/RETR or STOR by absolute path). A worker is
    /// only ever parked after a SUCCESSFUL transfer, so a desynced stream is
    /// dropped rather than recycled.
    fn supports_transfer_worker_reuse(&self) -> bool {
        false
    }

    /// Scheduler-facing provider scanner model.
    ///
    /// Defaults to a single locked session. Override only when list/stat/checksum
    /// work can run on independent workers without taking the GUI provider mutex
    /// for the duration of the remote scan.
    fn list_executor_kind(&self) -> ProviderListExecutorKind {
        ProviderListExecutorKind::LockedSingle
    }

    /// Maximum checker/list leases for clone-backed remote scan.
    fn list_executor_max_sessions(&self) -> u16 {
        1
    }

    /// Create an independent list/checker worker for clone-backed scan.
    fn clone_for_list(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
        Err(ProviderError::NotSupported("clone_for_list".to_string()))
    }

    /// Routing hint for the [`crate::transfer_router`] data-driven engine
    /// selector. Default implementation maps the [`ProviderType`] to a
    /// [`crate::transfer_router::ProviderHint`] without inspecting any
    /// server URL, which is the right answer for every provider except
    /// WebDAV (Nextcloud vs gateway vs vanilla discrimination needs the
    /// URL). The WebDAV provider overrides this method.
    fn router_hint(&self) -> crate::transfer_router::ProviderHint {
        crate::transfer_router::hints::from_provider_type(self.provider_type(), None, None)
    }

    /// Get scheduler-facing transfer capabilities for the Core DAG engine.
    ///
    /// This is deliberately stricter than the legacy hint surface: a provider
    /// can support `read_range()` for delta sync while still not being safe for
    /// concurrent Range downloads or file-level parallelism under the current
    /// executor. Defaults derive from existing hints and keep legacy providers
    /// on a single lease unless they advertise a real pool-backed path.
    fn transfer_capabilities(&self) -> crate::transfer_dag::TransferCapabilities {
        let mut caps = crate::transfer_dag::TransferCapabilities::from_provider_hints(
            self.provider_type(),
            &self.transfer_optimization_hints(),
            self.supports_server_side_copy(),
        );

        // DAG-P2-05: single source of truth for streaming part bodies. The
        // shaping profile reads this to reserve a streaming window (not the whole
        // part) of `buffer_bytes`, so it must reflect whether this provider
        // actually streams (i.e. overrides `upload_part_body`).
        caps.multipart_streaming_body = self.multipart_streams_part_body();
        caps.atomic_rename = self.atomic_replace_capability();
        caps.bulk_upload = crate::transfer_dag::Capability::from_bool(self.supports_bulk_upload());
        caps.bulk_download =
            crate::transfer_dag::Capability::from_bool(self.supports_bulk_download());

        if matches!(
            self.transfer_executor_kind(),
            ProviderTransferExecutorKind::HttpClonePool
                | ProviderTransferExecutorKind::SftpConnectionPool
                | ProviderTransferExecutorKind::FtpConnectionPool
        ) {
            caps.file_parallel = crate::transfer_dag::Capability::Supported;
            caps.session_pool = crate::transfer_dag::Capability::Supported;
            caps.max_file_slots = Some(self.transfer_executor_max_sessions().max(1));
        }

        // PD-SFTP-2 / PD-FTP-1: intra-file concurrent range is real once a
        // connection pool exists (N independent SSH/FTP connections +
        // seek/read), runtime-gated by the multi-thread cutoff in
        // `download()`. Flip honestly only behind a real pool kind, never
        // as a protocol claim. HTTP providers keep their own
        // `from_provider_hints` derivation untouched (this branch is
        // SFTP/FTP-only).
        if matches!(
            self.transfer_executor_kind(),
            ProviderTransferExecutorKind::SftpConnectionPool
                | ProviderTransferExecutorKind::FtpConnectionPool
        ) {
            caps.strict_concurrent_range_download = crate::transfer_dag::Capability::Supported;
        }

        if self.list_executor_kind() == ProviderListExecutorKind::HttpClonePool
            && self.clone_for_list().is_ok()
        {
            caps.list_parallel = crate::transfer_dag::Capability::Supported;
            caps.max_checker_slots = Some(self.list_executor_max_sessions().max(1));
        } else {
            caps.list_parallel = crate::transfer_dag::Capability::Unsupported;
            caps.max_checker_slots = Some(1);
        }

        caps
    }

    /// Override upload chunk size and download buffer size.
    /// Providers that support dynamic sizing should override this.
    fn set_chunk_sizes(&mut self, _upload: Option<u64>, _download: Option<u64>) {}

    /// Configure multi-thread download (rclone `--multi-thread-streams`).
    /// `streams = 1` disables the feature; otherwise files larger than `cutoff_bytes`
    /// are downloaded by splitting them into N concurrent Range requests.
    /// Providers that support concurrent Range downloads should override this.
    fn set_multi_thread_download(&mut self, _streams: usize, _cutoff_bytes: u64) {}

    /// Lower bound this provider enforces on the multi-thread download cutoff.
    /// `set_multi_thread_download` clamps to this value and the shared batch
    /// executor raises its segmented-download gate to it, so single-file and
    /// batch downloads agree. `0` (default) means the provider honors the
    /// caller's cutoff as-is.
    fn multi_thread_cutoff_floor(&self) -> u64 {
        0
    }

    /// Windows the single-file download path plans for `file_size` under the
    /// tuning set via `set_multi_thread_download`: the shared
    /// `plan_segment_count` rule with this provider's stored cutoff, stream
    /// cap and floor. `0`/`1` = single stream. Default: no multi-thread
    /// support. Providers overriding `set_multi_thread_download` should
    /// override this too and use it in their download gate, so the gate is
    /// the testable unit of the convergence table.
    fn planned_download_segments(&self, _file_size: u64) -> usize {
        0
    }

    /// Configure the SFTP read-ahead window for this provider instance.
    /// `None` explicitly disables read-ahead; `Some(n)` requests a bounded
    /// window. Providers other than SFTP ignore this setting.
    fn set_sftp_readahead(&mut self, _window: Option<usize>) {}

    /// Pin every later ranged read to one version of the object.
    ///
    /// A multi-stream download reads its windows in parallel, so an object
    /// replaced while they are in flight is assembled out of two versions and
    /// still has the length it should. Providers whose protocol carries a
    /// validator (an HTTP ETag) send it with each range, and the server
    /// refuses the read instead of serving the new bytes. Providers without
    /// one ignore this, and the caller compares the object before and after
    /// the transfer.
    fn set_range_validator(&mut self, _validator: Option<String>) {}

    /// Stop sending the version set with [`Self::set_range_validator`] as
    /// `If-Match`, and compare it and `size` with what each answer says about
    /// its object instead. A server that refuses `If-Match` on an object that
    /// did not change is read this way, so a window from another object is
    /// still refused. Providers without a validator ignore this; one that
    /// overrides [`Self::set_range_validator`] to send it must override this.
    /// Called on the workers of one file, which are clones of the session and
    /// end with it, so the session itself stays pinned for the next file.
    fn read_ranges_unpinned(&mut self, _size: u64) {}

    /// Whether this provider supports delta sync (rsync-style block transfer)
    fn supports_delta_sync(&self) -> bool {
        false
    }

    /// Read a byte range from a remote file (needed for delta sync)
    async fn read_range(
        &mut self,
        _path: &str,
        _offset: u64,
        _len: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        Err(ProviderError::NotSupported("read_range".to_string()))
    }

    /// Upload sessions the provider started but never finished, still
    /// billing their uploaded parts as storage until cancelled (Backblaze
    /// B2 `b2_start_large_file` sessions; `rclone cleanup` removes the same
    /// ones). `path` scopes the result to that folder and everything below
    /// it. The default `Ok(None)` means this provider has no such concept;
    /// callers must not report or cancel anything for it.
    async fn list_abandoned_uploads(
        &mut self,
        _path: &str,
    ) -> Result<Option<Vec<AbandonedUpload>>, ProviderError> {
        Ok(None)
    }

    /// Cancel one abandoned upload by the `id`
    /// [`Self::list_abandoned_uploads`] reported, releasing its parts. The
    /// default refuses: only a provider that lists them can cancel them.
    async fn cancel_abandoned_upload(&mut self, _id: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotSupported(
            "abandoned upload cancel".to_string(),
        ))
    }
}

/// A `stat` answer that says the provider cannot describe the path, as
/// opposed to one that failed. S3, Azure, Swift and B2 see no directory
/// behind a path without its trailing slash (NotFound); Box and GitHub fail
/// to parse the answer for a folder (ParseError). A transient failure
/// (network, server, timeout) says nothing about the path, and acting on it
/// as if the path were a directory reached the directory of the same name.
pub fn stat_cannot_describe(error: &ProviderError) -> bool {
    matches!(
        error,
        ProviderError::NotFound(_) | ProviderError::NotSupported(_) | ProviderError::ParseError(_)
    )
}

/// The one trashed item a `delete_permanent` of `path` may purge, among
/// `matches`: the items of the path's exact name trashed from the path's
/// folder. That trash can hold several generations of one name, and nothing
/// in the listing tells which of them was this path, so purging the first one
/// listed could hard-delete an item nobody named. That is refused, as Proton
/// refuses it: the item stays in the trash, which the provider empties on its
/// own schedule.
pub(crate) fn the_one_trashed_item<T>(
    path: &str,
    mut matches: Vec<T>,
) -> Result<Option<T>, ProviderError> {
    if matches.len() > 1 {
        return Err(ProviderError::ServerError(format!(
            "Not purged: {} items in the trash were deleted from the folder of {path} under its name, and the trash cannot tell which one it is",
            matches.len()
        )));
    }
    Ok(matches.pop())
}

/// The refusal of a directory that holds `entries` entries, as every backend
/// whose `rmdir` lists first says it.
/// A native conditional upload's confirmed create/skip result for agent backends.
pub(crate) async fn create_only_upload(
    provider: &mut dyn StorageProvider,
    local: &str,
    remote: &str,
) -> Result<bool, ProviderError> {
    match provider.upload_if_absent(local, remote, None).await {
        Ok(()) => Ok(true),
        Err(ProviderError::AlreadyExists(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn directory_not_empty(path: &str, entries: usize) -> ProviderError {
    ProviderError::DirectoryNotEmpty(format!(
        "{path} holds {entries} entr{}; delete it recursively to remove it with its content",
        if entries == 1 { "y" } else { "ies" }
    ))
}

/// Creates the folder `path` and every missing folder above it, as the
/// CLI's `put -r` does for its target before any upload: `Ok` and
/// `AlreadyExists` both mean the folder is there. `path` itself goes first:
/// when its parent exists, the usual case, that one request settles the
/// chain (a walk from the top asked again for every level that was already
/// there, and on Proton each of those is a refused create). Only when it
/// fails are the levels made from the top down. With `strict`, the first
/// failure of that walk stops it and comes back with the folder it was for;
/// without, failures are skipped, since backends with virtual folders refuse
/// a level that does not need to exist.
pub async fn create_folder_chain(
    provider: &mut dyn StorageProvider,
    path: &str,
    strict: bool,
) -> Result<(), (String, ProviderError)> {
    let ladder = crate::community_benchmark::benchmark_mkdir_ladder(path);
    let Some(deepest) = ladder.last() else {
        return Ok(());
    };
    if let Ok(()) | Err(ProviderError::AlreadyExists(_)) = provider.mkdir(deepest).await {
        return Ok(());
    }
    for folder in ladder {
        match provider.mkdir(&folder).await {
            Ok(()) | Err(ProviderError::AlreadyExists(_)) => {}
            Err(error) if strict => return Err((folder, error)),
            Err(_) => {}
        }
    }
    Ok(())
}

/// Remove `path` only if it is an empty directory: [`StorageProvider::rmdir`],
/// which refuses a directory that holds anything on every backend. The one
/// primitive behind `rm` without `-r`, the served FTP RMD and SFTP RMDIR, the
/// mount's rmdir, MCP and AeroAgent deletes without `recursive`, the CLI's
/// `rmdir` and `sync --delete`, and the GUI sync's empty-folder removal.
pub async fn remove_empty_directory(
    provider: &mut dyn StorageProvider,
    path: &str,
) -> Result<(), ProviderError> {
    provider.rmdir(path).await
}

/// Whether a failed listing of `path` says there is no folder there, so a
/// `delete` of it cannot take a folder's content along: only NotFound. Any
/// other failure (a timeout, a 503, a lost connection, a permission or parse
/// error) says nothing about the path, and acting on it as if the path were
/// a file could remove a folder nobody had looked at.
fn listing_says_no_folder(error: &ProviderError) -> bool {
    matches!(error, ProviderError::NotFound(_))
}

/// Delete `path` without recursing: a file, a link, or an empty directory.
///
/// `delete` of a folder removes it with its content on most backends, so a
/// non-recursive delete asks `stat` first and sends a directory through
/// `rmdir`, which refuses one that holds anything. A directory `stat` cannot
/// describe (see [`stat_cannot_describe`]) is found by listing it: a listing
/// with entries is refused the same way, an empty one is removed with
/// `rmdir` (an object-store directory marker) and, when that fails, `delete`
/// (a file `stat` could not see). A listing that failed goes on to `delete`
/// only when it says there is no folder there ([`listing_says_no_folder`]);
/// any other listing failure, and any other `stat` failure, is returned as
/// it is, with nothing removed.
pub async fn delete_non_recursive(
    provider: &mut dyn StorageProvider,
    path: &str,
) -> Result<(), ProviderError> {
    match provider.stat(path).await {
        Ok(entry) if entry.is_dir && !entry.is_symlink => {
            remove_empty_directory(provider, path).await
        }
        Ok(_) => provider.delete(path).await,
        Err(e) if stat_cannot_describe(&e) => match provider.list(path).await {
            Ok(children) if !children.is_empty() => Err(directory_not_empty(path, children.len())),
            Ok(_) => match provider.rmdir(path).await {
                Ok(()) => Ok(()),
                Err(_) => provider.delete(path).await,
            },
            Err(list_error) if listing_says_no_folder(&list_error) => provider.delete(path).await,
            Err(list_error) => Err(list_error),
        },
        Err(e) => Err(e),
    }
}

/// Recursive removal still uses the file verb for a file or a symlink.
/// Only a confirmed directory (including an object-store prefix discovered
/// by listing) reaches the provider's guarded recursive directory removal.
pub async fn delete_recursive(
    provider: &mut dyn StorageProvider,
    path: &str,
) -> Result<(), ProviderError> {
    let absolute = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{}/{path}", provider.pwd().await?)
    };
    if crate::sync_core::walk_path_key(&absolute.replace('\\', "/"))
        .trim_matches('/')
        .is_empty()
    {
        return Err(ProviderError::InvalidPath(
            "refusing to recursively delete the remote root".into(),
        ));
    }
    match provider.stat(path).await {
        Ok(entry) if entry.is_walkable_dir() => provider.rmdir_recursive(path).await,
        Ok(_) => provider.delete(path).await,
        Err(error) if stat_cannot_describe(&error) => match provider.list(path).await {
            Ok(children) => {
                crate::sync_core::listing_to_remove(path, children)?;
                provider.rmdir_recursive(path).await
            }
            Err(list_error) if listing_says_no_folder(&list_error) => {
                if matches!(error, ProviderError::NotFound(_)) {
                    Err(error)
                } else {
                    provider.delete(path).await
                }
            }
            Err(list_error) => Err(list_error),
        },
        Err(error) => Err(error),
    }
}

fn is_a_directory(path: &str) -> ProviderError {
    ProviderError::InvalidPath(format!(
        "{path} is a directory: this deletes files only; remove a directory with RMD or RMDIR"
    ))
}

/// Delete `path` only if it is not a directory: the served FTP DELE (RFC
/// 959) and SFTP REMOVE, which are file operations. Their directory verbs,
/// RMD and RMDIR, go through [`remove_empty_directory`]. Unlike
/// [`delete_non_recursive`], which `rm` uses, an empty directory is refused
/// too, with InvalidPath, and nothing is removed.
///
/// A `stat` that cannot describe the path is judged by listing it. A
/// listing with entries is a directory. An empty listing is one as well when
/// `stat` failed to parse the path (Box and GitHub fail that way on a
/// folder); after a NotFound it is an object-store name with nothing under
/// it, and the `delete` of the name without its slash leaves a folder's
/// marker alone. A listing that failed goes on to `delete` only when it says
/// there is no folder there ([`listing_says_no_folder`]).
pub async fn delete_file_only(
    provider: &mut dyn StorageProvider,
    path: &str,
) -> Result<(), ProviderError> {
    match provider.stat(path).await {
        Ok(entry) if entry.is_dir && !entry.is_symlink => Err(is_a_directory(path)),
        Ok(_) => provider.delete(path).await,
        Err(e) if stat_cannot_describe(&e) => match provider.list(path).await {
            Ok(children) if !children.is_empty() => Err(is_a_directory(path)),
            Ok(_) if !matches!(e, ProviderError::NotFound(_)) => Err(is_a_directory(path)),
            Ok(_) => provider.delete(path).await,
            Err(list_error) if listing_says_no_folder(&list_error) => provider.delete(path).await,
            Err(list_error) => Err(list_error),
        },
        Err(e) => Err(e),
    }
}

/// Refuse to stage a temporary that could not then be published.
///
/// Every "write a remote file in place" path in this tree has the same shape:
/// upload a temporary beside the target, check it, then put it in the
/// target's place. The last step is the one that can be refused, and asking
/// about it last is what made the refusal expensive: the temporary is already
/// on the server by then, so the error cannot honestly say that nothing was
/// written, and it cannot honestly say what is still lying around either.
///
/// Call this BEFORE the upload. It costs one capability question, which on
/// SFTP is one channel and one init, and it buys an error that names both
/// facts the reader needs: why this server cannot do it, and that their file
/// is untouched.
///
/// A backend whose replace sets the old item aside
/// ([`StorageProvider::replace_sets_aside`]) passes when nothing is at
/// `target`, which costs one more question: there is nothing to set aside,
/// so the publish is the rename onto a free name, one step that leaves no
/// moment without a file (the heal of a missing crypt marker, a legacy
/// marker migration). A backend whose replace is only its rename may have
/// no rename at all, so it is refused either way.
///
/// The answer says how to publish, and why: [`StagedPublish::Create`] when
/// the target was free and that alone let the backend through,
/// [`StagedPublish::Replace`] otherwise.
pub async fn ensure_atomic_replace(
    provider: &mut dyn StorageProvider,
    target: &str,
) -> Result<StagedPublish, ProviderError> {
    match staged_publish(provider, target).await? {
        Some(publish) => Ok(publish),
        None => Err(ProviderError::NotSupported(format!(
            "cannot replace `{target}` atomically: this server offers no way to put one file \
             over another in a single step, and doing it in two would leave a moment with no \
             file at all. Nothing was written and `{target}` is unchanged. To overwrite it \
             anyway, upload over it with `put`, which truncates and rewrites in place: that \
             is not atomic either, but it is your choice and its bad moment is a partial \
             file rather than no file."
        ))),
    }
}

/// [`ensure_atomic_replace`] for a crypt marker (`.aerocrypt.tsv` and the
/// legacy names): the same check, a refusal that fits a marker, and an
/// explicit opt-in for the backends whose replace sets the old file aside.
///
/// The way around a refused replace that [`ensure_atomic_replace`] offers is
/// to upload over the file with `put`. For a marker it is no way at all: the
/// new marker exists only inside the operation that built it (a slot added
/// or revoked, a migration, a header written for a headerless vault), so the
/// user has nothing to upload, and a marker rewritten in place and cut short
/// cannot open the vault. This refusal says what is true instead:
/// nothing was written, the vault is as it was, and the change needs a
/// server that can put one file over another in one step.
///
/// The operations that rewrite a marker already there (`crypt migrate-v4`
/// and the slot commands, in the CLI and in the app's slots dialog) may
/// replace it through a set-aside only with the user's consent
/// (`allow_non_atomic`, owner decision 2026-10-11): with it, a backend that
/// sets the old file aside passes as a replace when a marker is at
/// `target` and as a creation when the name is free (the consent is to
/// replace the marker that is there, not one written after the check), and
/// a backend that neither replaces atomically nor sets aside is refused,
/// before anything is staged. Without it the
/// check is [`ensure_atomic_replace`]'s, and on a set-aside backend the
/// refusal names the caller's opt-in (`opt_in`, its spelling of it) and what
/// it risks ([`marker_set_aside_opt_in_hint`]); `None` where the caller has
/// no opt-in. The publishes that only ever write onto a free name
/// (`crypt to-headed`, `crypt migrate-marker`, the heal of a missing marker,
/// the legacy marker migration) pass `false` and `None`.
pub async fn ensure_marker_replace(
    provider: &mut dyn StorageProvider,
    target: &str,
    allow_non_atomic: bool,
    opt_in: Option<&str>,
) -> Result<StagedPublish, ProviderError> {
    match staged_publish(provider, target).await? {
        Some(publish) => Ok(publish),
        // The consent covers the one case it was asked for: a set-aside
        // backend and a marker at the target. Onto a free name the publish
        // stays the creation above, so a marker another client writes after
        // this check is refused by the rename, never set aside and deleted.
        None if allow_non_atomic && provider.replace_sets_aside() => Ok(StagedPublish::Replace),
        None if allow_non_atomic => Err(ProviderError::NotSupported(marker_refusal(target))),
        None => {
            let refusal = marker_refusal(target);
            Err(ProviderError::NotSupported(
                match opt_in.filter(|_| provider.replace_sets_aside()) {
                    Some(opt_in) => format!("{refusal} {}", marker_set_aside_opt_in_hint(opt_in)),
                    None => refusal,
                },
            ))
        }
    }
}

fn marker_refusal(target: &str) -> String {
    format!(
        "cannot write the crypt marker `{target}` on this server: it offers no way to put one \
         file over another in a single step, and replacing a marker in two would leave the \
         vault a moment without one. Nothing was written and the vault is as it was. \
         Uploading a marker by hand is no way around it: the new one exists only inside this \
         operation, and a marker rewritten in place and cut short cannot open the vault. Run \
         it where the same storage is reached through a server that replaces in one step \
         (SFTP with `posix-rename@openssh.com`, for one)."
    )
}

/// The sentence a marker refusal adds on a backend whose replace sets the
/// previous file aside: the opt-in `opt_in` and the risks the user takes
/// with it, the ones the set-aside has (`replace_by_setting_aside`).
pub fn marker_set_aside_opt_in_hint(opt_in: &str) -> String {
    format!(
        "To replace it anyway, pass {opt_in}: the current marker is renamed aside, the new \
         one moves into its place, and the old one is then deleted. For that moment the \
         vault has no marker, and anyone opening it then is refused. If the operation is \
         cut off in between, the marker is left under a `.aeroftp-replaced-` name in the \
         same folder and has to be renamed back by hand. On storage that keeps a trash or \
         file versions, the previous marker stays recoverable there after it is deleted."
    )
}

/// The error for copies of the previous marker still on the server after a
/// revocation, shared by the app and the CLI.
pub fn revoked_marker_copies_left(left: &[(String, ProviderError)]) -> String {
    let listed = left
        .iter()
        .map(|(path, e)| format!("{path} ({e})"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "The marker was updated and the slot is revoked in it, but a copy of the previous \
         marker could not be confirmed gone: {listed}. Such a copy still opens the vault with \
         the revoked factor. Delete every `.aeroftp-replaced-*..aerocrypt.tsv` in that folder \
         by hand."
    )
}

/// How a crypt marker that already exists can be replaced on this backend,
/// for a dialog that asks the user's consent before it offers the operation
/// ([`ensure_marker_replace`] decides the same at publish time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MarkerReplaceMode {
    /// One step: no consent needed.
    Atomic,
    /// Through a set-aside: possible with the user's consent.
    SetsAside,
    /// Not at all on this backend.
    Unsupported,
}

/// [`MarkerReplaceMode`] of `provider`.
pub async fn marker_replace_mode(
    provider: &mut dyn StorageProvider,
) -> Result<MarkerReplaceMode, ProviderError> {
    Ok(if provider.supports_atomic_replace().await? {
        MarkerReplaceMode::Atomic
    } else if provider.replace_sets_aside() {
        MarkerReplaceMode::SetsAside
    } else {
        MarkerReplaceMode::Unsupported
    })
}

/// The check behind [`ensure_atomic_replace`] and [`ensure_marker_replace`]:
/// how to publish, or `None` where this backend cannot do it.
async fn staged_publish(
    provider: &mut dyn StorageProvider,
    target: &str,
) -> Result<Option<StagedPublish>, ProviderError> {
    if provider.supports_atomic_replace().await? {
        return Ok(Some(StagedPublish::Replace));
    }
    if provider.replace_sets_aside() && !provider.exists(target).await? {
        return Ok(Some(StagedPublish::Create));
    }
    Ok(None)
}

/// The preflight of an edit that publishes a staged temporary with
/// [`StorageProvider::replace`] (CLI `edit`, AeroAgent `remote_edit`). Call it
/// BEFORE the upload, so a refusal can say that nothing was written (G119).
///
/// A backend that replaces atomically passes. Without the opt-in any other
/// one refuses as [`ensure_atomic_replace`] does, and the refusal names the
/// opt-in (`opt_in`, the caller's spelling of it) only where it can work: a
/// backend whose replace sets the previous file aside
/// ([`StorageProvider::replace_sets_aside`]). With the opt-in that backend
/// passes, and every other one is refused here: its replace would refuse
/// the taken name after the temporary had been uploaded.
///
/// The crypt and AeroCrypt marker paths call [`ensure_marker_replace`],
/// which has its own opt-in and its own refusal.
///
/// The answer is the publish, as for [`ensure_atomic_replace`]: on a
/// set-aside backend the opt-in is a replace of the file still at the
/// target, and onto a free name (the file went away after it was read) the
/// publish is a creation with or without it, so a file another client puts
/// there after the check is refused by the rename, not set aside and
/// deleted under an edit made from what was read before.
pub async fn ensure_edit_can_replace(
    provider: &mut dyn StorageProvider,
    target: &str,
    allow_non_atomic: bool,
    opt_in: &str,
) -> Result<StagedPublish, ProviderError> {
    if allow_non_atomic {
        // The opt-in covers the one case it was asked for, a set-aside
        // backend and a file at the target, as for a marker
        // ([`ensure_marker_replace`]).
        return match staged_publish(provider, target).await? {
            Some(publish) => Ok(publish),
            None if provider.replace_sets_aside() => Ok(StagedPublish::Replace),
            None => Err(ProviderError::NotSupported(opt_in_cannot_set_aside(
                target, opt_in,
            ))),
        };
    }
    match ensure_atomic_replace(provider, target).await {
        Err(ProviderError::NotSupported(refusal)) if provider.replace_sets_aside() => Err(
            ProviderError::NotSupported(format!("{refusal} {}", set_aside_opt_in_hint(opt_in))),
        ),
        other => other,
    }
}

/// How a temporary staged beside its target goes into the target's place,
/// as [`ensure_atomic_replace`], [`ensure_marker_replace`] or
/// [`ensure_edit_can_replace`] answered before it was staged. The answer
/// carries why the check passed, and the publish keeps to it: publish with
/// [`StagedPublish::publish`], never with a bare [`StorageProvider::replace`].
///
/// The check and the publish are separate requests (CodeRabbit on #1154).
/// On a backend that replaces atomically the check passes whatever is at
/// the target and the publish replaces it: whoever writes last wins, which
/// is what a replace is. A backend whose replace sets the old item aside
/// passes without an opt-in only because nothing was at the target, and
/// with one it is a replace only of an item the check found there; onto a
/// name found free a replace would set aside and delete an item another
/// client put there in between. Its publish is therefore the rename, which refuses
/// a taken name. On WebDAV (a MOVE with `Overwrite: F`, 412), Dropbox,
/// Koofr, kDrive (409) and Drime (a rename within one folder) the server
/// refuses it, which closes that window. MEGA, Filen and FileLu keep two
/// items under one name, so their rename looks for the name first: an item
/// written between that look and the move ends up beside ours under the
/// same name, and neither is deleted.
///
/// Bind the answer (`let publish = ensure_atomic_replace(..)?`): the
/// `must_use` below catches one dropped by `?;`, not one an `if let Err`
/// never bound.
#[must_use = "publish with `StagedPublish::publish`: a bare `replace` deletes what another \
              client wrote at a target the check found free"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedPublish {
    /// [`StorageProvider::replace`]: the backend replaces atomically, or an
    /// edit opted into the replace that sets the old file aside.
    Replace,
    /// [`StorageProvider::rename`]: the check passed only because nothing was
    /// at the target, so the target has to be free still.
    Create,
}

impl StagedPublish {
    /// Put the staged `from` at `to`. Under [`StagedPublish::Create`] an item
    /// found at `to` is left as it is, and the answer is AlreadyExists: nothing
    /// was published. On any error the caller deletes `from`, as after every
    /// other failed publish.
    pub async fn publish(
        self,
        provider: &mut dyn StorageProvider,
        from: &str,
        to: &str,
    ) -> Result<(), ProviderError> {
        match self {
            Self::Replace => provider.replace(from, to).await,
            Self::Create => match provider.rename(from, to).await {
                Err(ProviderError::AlreadyExists(_)) => Err(ProviderError::AlreadyExists(format!(
                    "{to} was free when checked and is taken now: another client wrote it in \
                     the meantime. It was left as it is and nothing was published"
                ))),
                outcome => outcome,
            },
        }
    }
}

/// The sentence an edit refusal adds on a backend whose replace sets the
/// previous file aside: the opt-in `opt_in` and what it does.
pub fn set_aside_opt_in_hint(opt_in: &str) -> String {
    format!(
        "To edit it anyway, pass {opt_in}: the previous file is renamed aside, the new one \
         moves into its place, and the old one is then deleted. There is a short moment \
         with no file, and the old one is not lost."
    )
}

/// The refusal of an edit's non-atomic opt-in on a backend whose replace
/// neither works in one step nor sets the previous file aside.
pub fn opt_in_cannot_set_aside(target: &str, opt_in: &str) -> String {
    format!(
        "cannot edit `{target}` with {opt_in}: this server can neither put one file over \
         another in a single step nor set the previous file aside first, so the new file \
         could not be put in its place. Nothing was written and `{target}` is unchanged."
    )
}

/// The Unix mode in a permission string as providers report it: nine
/// `rwx` letters (`rw-r--r--`), the same after a type letter as `ls` and
/// SFTP write it (`-rw-r--r--`), or octal (`644`, `0644`, the MLSD
/// `unix.mode` fact). `s`, `S`, `t` and `T` carry the setuid, setgid and
/// sticky bits. `None` for anything else, such as the MLSD `perm` fact
/// (`adfrw`), which lists the operations allowed and is not a mode.
pub fn permission_mode(permissions: &str) -> Option<u32> {
    let text = permissions.trim();
    if !text.is_ascii() || text.is_empty() {
        return None;
    }
    if text.len() <= 6 && text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return u32::from_str_radix(text, 8).ok().map(|mode| mode & 0o7777);
    }
    // `ls -l` marks an ACL or extended attributes after the nine letters.
    let letters = text.trim_end_matches(['+', '@', '.']);
    let letters = match letters.len() {
        10 => &letters[1..],
        9 => letters,
        _ => return None,
    };
    let mut mode = 0;
    // Owner, group, others; the third letter of each also carries setuid,
    // setgid and sticky: lower case with `x`, upper case without.
    for (class, triplet) in letters.as_bytes().chunks(3).enumerate() {
        let shift = 6 - 3 * class as u32;
        let (special, with_x, without_x) = match class {
            0 => (0o4000, b's', b'S'),
            1 => (0o2000, b's', b'S'),
            _ => (0o1000, b't', b'T'),
        };
        match triplet[0] {
            b'r' => mode |= 4 << shift,
            b'-' => {}
            _ => return None,
        }
        match triplet[1] {
            b'w' => mode |= 2 << shift,
            b'-' => {}
            _ => return None,
        }
        match triplet[2] {
            b'x' => mode |= 1 << shift,
            b'-' => {}
            letter if letter == with_x => mode |= (1 << shift) | special,
            letter if letter == without_x => mode |= special,
            _ => return None,
        }
    }
    Some(mode)
}

/// What an edit that publishes a staged temporary with
/// [`StorageProvider::replace`] carries over from the file it replaces
/// (CLI `edit`, MCP and CLI-agent `aeroftp_edit`, AeroAgent `remote_edit`).
///
/// The replace puts a NEW file in the target's place, so nothing the server
/// kept on the old one survives unless the edit copies it: on SFTP the mode
/// came back as the server default (a 0600 `.env` became 0644, a 0755
/// script lost its `x`). An upload over the file in place, which the GUI
/// edit made until 4.2.0, truncated the same file and kept it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOriginal {
    /// Nothing to carry over: the provider reports no permissions, or has no
    /// `chmod` to set them with.
    Nothing,
    /// The Unix mode to set on the temporary before the replace.
    Mode(u32),
    /// Permissions the provider reports that are not a Unix mode (an MLSD
    /// `perm` fact), so the new file gets the server's default ones.
    Unreadable(String),
}

impl EditOriginal {
    /// What an edit of `entry` carries over; `can_chmod` is
    /// [`StorageProvider::supports_chmod`].
    pub fn of(entry: &RemoteEntry, can_chmod: bool) -> Self {
        match entry.permissions.as_deref() {
            Some(permissions) if can_chmod => match permission_mode(permissions) {
                Some(mode) => Self::Mode(mode),
                None => Self::Unreadable(permissions.to_string()),
            },
            _ => Self::Nothing,
        }
    }
}

/// Refuse an edit of a symbolic link, BEFORE anything is staged. The
/// replace would put a regular file in the link's place, and the file the
/// link points to, the one the caller meant, would stay as it was. The
/// refusal names that file, resolved against the link's folder when the
/// link is relative, so the caller can edit it instead.
pub fn refuse_edit_of_symlink(entry: &RemoteEntry, target: &str) -> Result<(), String> {
    if !entry.is_symlink {
        return Ok(());
    }
    let instead = match entry.link_target.as_deref() {
        Some(link) if !link.is_empty() => {
            let resolved = match (link.starts_with('/'), target.rsplit_once('/')) {
                (false, Some((parent, _))) => format!("{parent}/{link}"),
                _ => link.to_string(),
            };
            format!("edit the file it points to, `{resolved}`, instead")
        }
        _ => "edit the file it points to instead".to_string(),
    };
    Err(format!(
        "cannot edit `{target}`: it is a symbolic link, and publishing the edit would put a \
         regular file in the link's place while the file it points to stays unchanged; \
         {instead}. Nothing was written and `{target}` is unchanged."
    ))
}

/// The warning of an edit of `target` whose new file could not be given the
/// mode `mode` of the old one because `chmod` failed with `error`.
pub fn edit_mode_not_kept(target: &str, mode: u32, error: &str) -> String {
    format!(
        "edited `{target}`, but its permissions ({mode:04o}) could not be set on the new \
         file ({error}): it has the server's default permissions now; set them again with \
         chmod"
    )
}

/// The warning of an edit of `target` whose permissions, as the provider
/// reports them (`permissions`), are not a mode that can be set again.
pub fn edit_permissions_not_readable(target: &str, permissions: &str) -> String {
    format!(
        "edited `{target}`, but its permissions (`{permissions}`) are not a Unix mode that \
         can be set again: the new file has the server's default permissions"
    )
}

/// Look at the target of an edit BEFORE anything is staged: a symbolic
/// link is refused ([`refuse_edit_of_symlink`]), and the answer is what the
/// temporary must carry ([`EditOriginal`]). A `stat` that cannot describe
/// the path ([`stat_cannot_describe`]) leaves nothing to carry over, as
/// before this look existed; any other `stat` failure is returned, with
/// nothing written.
pub async fn inspect_edit_target(
    provider: &mut dyn StorageProvider,
    target: &str,
) -> Result<EditOriginal, ProviderError> {
    let entry = match provider.stat(target).await {
        Ok(entry) => entry,
        Err(e) if stat_cannot_describe(&e) => return Ok(EditOriginal::Nothing),
        Err(e) => return Err(e),
    };
    refuse_edit_of_symlink(&entry, target).map_err(ProviderError::InvalidPath)?;
    Ok(EditOriginal::of(&entry, provider.supports_chmod()))
}

/// Carry `original` over to the staged temporary `temp` of an edit of
/// `target`: after its upload, before the replace. Best effort: a `chmod`
/// the server refuses does not fail an edit that is otherwise done, and the
/// answer is the warning that says what was not kept, for the caller to
/// show once the replace has succeeded.
pub async fn keep_edit_original(
    provider: &mut dyn StorageProvider,
    temp: &str,
    target: &str,
    original: &EditOriginal,
) -> Option<String> {
    match original {
        EditOriginal::Nothing => None,
        EditOriginal::Unreadable(permissions) => {
            Some(edit_permissions_not_readable(target, permissions))
        }
        EditOriginal::Mode(mode) => match provider.chmod(temp, *mode).await {
            Ok(()) => None,
            Err(e) => Some(edit_mode_not_kept(target, *mode, &e.to_string())),
        },
    }
}

/// The name an item displaced by a replace takes until it is deleted, on a
/// backend that can neither overwrite on a move nor swap two items in one
/// call (MEGA, Filen, FileLu, Google Drive for folders, and through
/// [`replace_by_setting_aside`] Dropbox, Koofr, Drime, kDrive and Dosya), or whose
/// overwriting move deletes the destination first (WebDAV, through the same
/// helper). Their `replace` renames the item at the destination to this,
/// moves the new one in, and only then deletes it: no step can lose either
/// item, and the name is hidden and unique so it never meets another. The
/// destination is empty between the first two steps, which is why those
/// backends answer `false` to [`StorageProvider::supports_atomic_replace`].
///
/// The marker comes before the name, so the name never begins with `.ht`,
/// which Apache's default configuration refuses (`<Files ".ht*">`): with
/// the name first, setting `html.txt` aside on such a WebDAV server was a
/// 403 before anything moved.
pub(crate) fn set_aside_name(name: &str) -> String {
    let unique = uuid::Uuid::new_v4().simple().to_string();
    format!(".aeroftp-replaced-{}.{name}", &unique[..8])
}

/// [`set_aside_name`] in at most `max` characters, for a server that holds
/// no longer name: the end of `name` is what gives way, never the marker. A
/// space the cut leaves at the end goes too: some servers trim it.
fn set_aside_name_within(name: &str, max: usize) -> String {
    let aside = set_aside_name(name);
    if aside.chars().count() <= max {
        return aside;
    }
    let kept: String = aside.chars().take(max).collect();
    kept.trim_end().to_string()
}

/// Whether `entry` is a copy of `name` set aside by [`set_aside_name`]:
/// `.aeroftp-replaced-` and eight lowercase hex digits, a dot, then `name`.
pub(crate) fn is_set_aside_copy_of(entry: &str, name: &str) -> bool {
    entry
        .strip_prefix(".aeroftp-replaced-")
        .and_then(|rest| rest.split_at_checked(8))
        .is_some_and(|(hex, rest)| {
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && rest.strip_prefix('.') == Some(name)
        })
}

/// Delete every copy of `dir`/`name` that a set-aside replace left in `dir`
/// (its delete failed, or the run that made it was cut off), this run's and
/// any earlier one's. Answers the copies that are still there, with why:
/// the ones whose delete failed, or, when `dir` could not be listed, `dir`
/// itself with the listing error, since then nothing says there are none.
///
/// For a crypt marker after a revocation (`remove-slot`, `rotate-slot`) a
/// copy is not litter: it still opens with the factor just revoked, so the
/// caller reports what is left as an error (policy C, owner 2026-10-11).
pub async fn remove_set_aside_copies(
    provider: &mut dyn StorageProvider,
    dir: &str,
    name: &str,
) -> Vec<(String, ProviderError)> {
    let entries = match provider.list(dir).await {
        Ok(entries) => entries,
        Err(e) => return vec![(dir.to_string(), e)],
    };
    let mut left = Vec::new();
    for entry in entries {
        if entry.is_dir || !is_set_aside_copy_of(&entry.name, name) {
            continue;
        }
        let path = if dir.ends_with('/') {
            format!("{dir}{}", entry.name)
        } else {
            format!("{dir}/{}", entry.name)
        };
        if let Err(e) = provider.delete(&path).await {
            left.push((path, e));
        }
    }
    left
}

/// The error of a set-aside replace whose move of the new item into `to`
/// failed: `error` alone when the item set aside as `aside` got its name
/// back, and both failures with where that item is when it did not.
pub(crate) fn set_aside_move_failed(
    to: &str,
    aside: &str,
    error: ProviderError,
    restored: Result<(), ProviderError>,
) -> ProviderError {
    match restored {
        Ok(()) => error,
        Err(restore) => ProviderError::Other(format!(
            "replace could not move the new item to {to} ({error}), and giving the previous one \
             its name back failed too ({restore}): it is kept as {aside}"
        )),
    }
}

/// Report the leftover of a set-aside replace that put the new item in
/// place but could not delete the one set aside as `aside`. The replace is
/// done, so it is a success: an error made callers undo or retry a replace
/// that had happened (a WebDAV client retrying the MOVE, an edit deleting
/// its temporary). What is left over goes to the log, and to the pending
/// warnings a front end renders its own way ([`take_warnings`]): the log
/// reaches no one where no subscriber is installed (the CLI without `-v` or
/// `RUST_LOG`, `serve webdav`), and the leftover is a hidden name holding
/// the old content, which no one would otherwise find.
pub(crate) fn report_set_aside_leftover(to: &str, aside: &str, error: &ProviderError) {
    let message = format!(
        "replaced {to}, but deleting the previous version, set aside as {aside}, failed: \
         {error}; delete it by hand"
    );
    tracing::warn!("{message}");
    report_warning(message);
}

/// Keep `message` for the front end to show ([`take_warnings`]): a warning
/// the user should see that a successful call cannot return. Inside
/// [`CallWarnings::scope`] it is kept for that call; elsewhere it goes to
/// the process queue. When the front end never asks (the GUI, which has the
/// log), the oldest go first and are counted, so the queue stays bounded and
/// the newest survive.
pub fn report_warning(message: String) {
    let mut message = Some(message);
    let _ = CALL_WARNINGS.try_with(|call| {
        if let Some(message) = message.take() {
            call.lock().push(message);
        }
    });
    if let Some(message) = message {
        with_pending_warnings(|pending| pending.push(message));
    }
}

/// Held for its whole length by every test that calls [`report_warning`] or
/// [`take_warnings`] outside a [`CallWarnings::scope`]: the process queue is
/// one for all the tests of a run, which cargo runs in parallel, so without
/// it one test drains another's warning or leaves it an extra one. An async
/// test takes it with `.lock().await`, a plain one with `.blocking_lock()`.
/// Pinned by `every_test_of_the_process_warning_queue_holds_its_lock`.
#[cfg(test)]
pub(crate) static WARNING_QUEUE_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// Take the warnings reported since the last call, oldest first, for the
/// front end to show in its own format (the CLI: a line on stderr, or a JSON
/// object there with `--json`; MCP: a text block of the tool result): inside
/// [`CallWarnings::scope`] the call's own, then the process queue's. When
/// some were dropped to keep a queue bounded, the first says how many.
pub fn take_warnings() -> Vec<String> {
    let mut taken = CALL_WARNINGS
        .try_with(CallWarnings::take)
        .unwrap_or_default();
    taken.extend(with_pending_warnings(PendingWarnings::take));
    taken
}

/// The warnings one call reports, kept apart from the process queue so they
/// reach that call's answer and no other: a server answering several calls
/// at once (MCP, `serve webdav`) gave one call's warning to whichever call
/// took the queue next. They stay readable after the call is dropped (a
/// timeout, a cancellation).
#[derive(Clone, Default)]
pub struct CallWarnings(std::sync::Arc<std::sync::Mutex<PendingWarnings>>);

tokio::task_local! {
    static CALL_WARNINGS: CallWarnings;
}

impl CallWarnings {
    /// Run `call`, keeping here what it reports through [`report_warning`].
    pub async fn scope<F: std::future::Future>(&self, call: F) -> F::Output {
        CALL_WARNINGS.scope(self.clone(), call).await
    }

    /// Take what the call reported so far, oldest first.
    pub fn take(&self) -> Vec<String> {
        self.lock().take()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PendingWarnings> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Default)]
struct PendingWarnings {
    messages: std::collections::VecDeque<String>,
    dropped: usize,
}

impl PendingWarnings {
    fn push(&mut self, message: String) {
        if self.messages.len() == MAX_PENDING_WARNINGS {
            self.messages.pop_front();
            self.dropped += 1;
        }
        self.messages.push_back(message);
    }

    fn take(&mut self) -> Vec<String> {
        let mut taken = Vec::with_capacity(self.messages.len() + 1);
        if self.dropped > 0 {
            taken.push(format!(
                "{} earlier warnings were dropped before anyone read them",
                self.dropped
            ));
            self.dropped = 0;
        }
        taken.extend(self.messages.drain(..));
        taken
    }
}

const MAX_PENDING_WARNINGS: usize = 64;

/// The queue of [`report_warning`]: one for the process, and one per thread
/// in this crate's tests, so a test reads only the warnings it caused.
#[cfg(not(test))]
fn with_pending_warnings<R>(f: impl FnOnce(&mut PendingWarnings) -> R) -> R {
    static PENDING: std::sync::Mutex<PendingWarnings> = std::sync::Mutex::new(PendingWarnings {
        messages: std::collections::VecDeque::new(),
        dropped: 0,
    });
    let mut pending = PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut pending)
}

#[cfg(test)]
fn with_pending_warnings<R>(f: impl FnOnce(&mut PendingWarnings) -> R) -> R {
    thread_local! {
        static PENDING: std::cell::RefCell<PendingWarnings> =
            std::cell::RefCell::new(PendingWarnings::default());
    }
    PENDING.with(|pending| f(&mut pending.borrow_mut()))
}

/// Refuse `rename(from, to)` when `to` is taken, on a backend whose own move
/// would overwrite the item there, move the source inside it, or put a
/// second item beside it under the same name. The trait promises none of
/// that happens, and these backends have no call that refuses on their own.
///
/// `stat` of `to` decides: found is AlreadyExists, not found is free, and any
/// other answer is passed on (the rename does not go out on a guess). The one
/// exception is a rename that only changes the letter case: a
/// case-insensitive backend finds the source itself under the new spelling
/// and reports the name it has stored, so an entry named exactly like the
/// source is the source. A backend that echoes the spelling it was asked for
/// makes such a rename refused, which is the safe way to be wrong.
///
/// The look and the move are separate requests, so an item created at `to`
/// between them is still overwritten or doubled: the window is declared, not
/// closed, on every backend that uses this.
pub(crate) async fn refuse_occupied_destination(
    provider: &mut dyn StorageProvider,
    from: &str,
    to: &str,
) -> Result<(), ProviderError> {
    match provider.stat(to).await {
        Ok(found) if is_the_source_under_another_case(from, to, &found.name) => Ok(()),
        Ok(_) => Err(ProviderError::AlreadyExists(to.to_string())),
        Err(ProviderError::NotFound(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Put `from` in place of `to` on a backend whose rename refuses a taken
/// name and which has no call that overwrites: the item at `to` is renamed
/// aside under [`set_aside_name`], `from` is renamed in, and only then is
/// the one set aside deleted. If the rename in fails, the item set aside
/// gets its name back (see [`set_aside_move_failed`]); if the final delete
/// fails, the replace is done and the leftover is reported (see
/// [`report_set_aside_leftover`]). Onto a free name, or onto the source
/// itself under another letter case, it is the rename; across file and
/// folder it is refused before anything changes. `to` is empty between the
/// first two steps, so a backend that uses this answers `false` to
/// [`StorageProvider::supports_atomic_replace`].
///
/// `from` and `to` are the backend's resolved absolute paths.
pub(crate) async fn replace_by_setting_aside(
    provider: &mut dyn StorageProvider,
    from: &str,
    to: &str,
) -> Result<(), ProviderError> {
    replace_by_setting_aside_within(provider, from, to, |_| usize::MAX).await
}

/// [`replace_by_setting_aside`] on a server that refuses longer names:
/// `name_max` is the most characters a name holds there, for a folder
/// (`true`) or a file.
pub(crate) async fn replace_by_setting_aside_within(
    provider: &mut dyn StorageProvider,
    from: &str,
    to: &str,
    name_max: fn(bool) -> usize,
) -> Result<(), ProviderError> {
    let (from, to) = (from.trim_end_matches('/'), to.trim_end_matches('/'));
    if from == to {
        return Ok(());
    }
    let occupant = match provider.stat(to).await {
        Ok(found) if !is_the_source_under_another_case(from, to, &found.name) => found,
        Ok(_) | Err(ProviderError::NotFound(_)) => return provider.rename(from, to).await,
        Err(e) => return Err(e),
    };
    let source = provider.stat(from).await?;
    refuse_replace_across_types(to, source.is_dir, occupant.is_dir)?;
    let (parent, name) = to.rsplit_once('/').unwrap_or(("", to));
    let aside = set_aside_name_within(name, name_max(occupant.is_dir));
    let aside = format!("{parent}/{aside}");

    provider.rename(to, &aside).await?;
    if let Err(e) = provider.rename(from, to).await {
        let restored = provider.rename(&aside, to).await;
        return Err(set_aside_move_failed(to, &aside, e, restored));
    }
    let removed = if occupant.is_dir {
        provider.rmdir_recursive(&aside).await
    } else {
        provider.delete(&aside).await
    };
    if let Err(e) = removed {
        report_set_aside_leftover(to, &aside, &e);
    }
    Ok(())
}

/// The error of a rename done in two steps (a move that keeps the name and
/// a rename in place, in either order) whose second step failed with
/// `error` after the first had succeeded. When the first step was undone
/// nothing changed, and `error` is the answer as it came. When the undo
/// failed too, the item is at `now_at`: the error names both failures and
/// that path, and is never AlreadyExists, which would say nothing changed.
///
/// Declared, not closed: a second step whose answer was lost after the
/// server applied it (a timeout) reads as failed, so the undo moves back an
/// item that had arrived, or the error names a place it has left. No
/// backend that renames in two steps offers a way to ask which it was.
pub(crate) fn second_step_failed(
    from: &str,
    to: &str,
    now_at: &str,
    error: ProviderError,
    undone: Result<(), ProviderError>,
) -> ProviderError {
    match undone {
        Ok(()) => error,
        Err(undo) => ProviderError::Other(format!(
            "renaming {from} to {to} stopped halfway: the second step failed ({error}) and \
             undoing the first failed too ({undo}): the item is now at {now_at}"
        )),
    }
}

/// Drop from a path-keyed id cache the entry for `path` and every entry
/// under it. After a rename or a replace the ids cached for the old path,
/// the new one and everything below them point at items that moved or went
/// to the trash: a later lookup would act on the wrong item.
pub(crate) fn forget_cached_subtree<V>(cache: &mut HashMap<String, V>, path: &str) {
    let path = path.trim_end_matches('/');
    let below = format!("{path}/");
    cache.retain(|cached, _| cached != path && !cached.starts_with(&below));
}

/// `forget_cached_subtree` under every capitalization of `path`: a key cached
/// under another capitalization of `path`, or of a folder above it, is
/// forgotten too. On a backend whose paths ignore letter case (OneDrive, Box)
/// such a key names the same item. On one that resolves a name ignoring case
/// only as a fallback (kDrive, Drime, Internxt, Google Drive's name search)
/// it may name the same item, and forgetting a sibling of another case costs
/// one lookup, while keeping a stale id sends a later write to a moved or
/// trashed item. Keys are never lowercased: where `A` and `a` are two items
/// they stay two keys.
pub(crate) fn forget_cached_subtree_ignoring_case<V>(cache: &mut HashMap<String, V>, path: &str) {
    let path = path.trim_end_matches('/').to_lowercase();
    let below = format!("{path}/");
    cache.retain(|cached, _| {
        let cached = cached.to_lowercase();
        cached != path && !cached.starts_with(&below)
    });
}

/// Whether the cache key `cached` names `path` or a folder on the way to
/// it, under any capitalization, with or without a leading slash. The root
/// (an empty or `/` key) is never on the way: it is not a folder another
/// client can move.
pub(crate) fn is_on_the_way_to(cached: &str, path: &str) -> bool {
    let cached = cached.trim_matches('/').to_lowercase();
    let path = path.trim_matches('/').to_lowercase();
    !cached.is_empty()
        && (path == cached
            || path
                .strip_prefix(cached.as_str())
                .is_some_and(|rest| rest.starts_with('/')))
}

/// Forget the cached ids of `path` and of every folder on the way to it,
/// the root kept. A version action names one file and binds what it does
/// to the id it finds there: a folder id cached before another client moved
/// that folder away still answers the old folder, and the file found in it
/// is no longer the file at the path. So a version action walks its path
/// again, each name looked up in the folder the server just returned.
pub(crate) fn forget_cached_ancestors<V>(cache: &mut HashMap<String, V>, path: &str) {
    cache.retain(|cached, _| !is_on_the_way_to(cached, path));
}

/// Whether the item `stat(to)` found, named `found_name`, is the source of a
/// rename that only changes the letter case, found again by a
/// case-insensitive backend under the name it has stored.
pub(crate) fn is_the_source_under_another_case(from: &str, to: &str, found_name: &str) -> bool {
    let (from, to) = (from.trim_end_matches('/'), to.trim_end_matches('/'));
    from != to
        && from.to_lowercase() == to.to_lowercase()
        && found_name == from.rsplit('/').next().unwrap_or(from)
}

/// Refuse a replace that would put a file in place of a folder or a folder
/// in place of a file. On a backend that sets the old item aside and then
/// deletes it, a file replacing a folder deleted the whole folder, contents
/// and all (for good on FileLu, which has no trash), to leave a file under
/// its name. Nothing a caller means by "replace" asks for that, so it is
/// refused before anything changes. AlreadyExists, because the destination
/// is taken by an item this call will not displace.
pub(crate) fn refuse_replace_across_types(
    to: &str,
    source_is_dir: bool,
    occupant_is_dir: bool,
) -> Result<(), ProviderError> {
    if source_is_dir == occupant_is_dir {
        return Ok(());
    }
    let (occupant, source) = if occupant_is_dir {
        ("folder", "file")
    } else {
        ("file", "folder")
    };
    Err(ProviderError::AlreadyExists(format!(
        "{to} is a {occupant}, and a replace puts a {source} only in place of a {source}: \
         nothing was changed"
    )))
}

/// The native Proton Drive client for a profile with `proton_mode=native`.
#[cfg(feature = "proton-native")]
fn native_proton_provider(config: ProtonConfig) -> Result<Box<dyn StorageProvider>, ProviderError> {
    Ok(Box::new(
        proton_native::provider::ProtonNativeProvider::new(config),
    ))
}

/// Without the `proton-native` feature a native profile is refused, not
/// connected through the CLI.
#[cfg(not(feature = "proton-native"))]
fn native_proton_provider(
    _config: ProtonConfig,
) -> Result<Box<dyn StorageProvider>, ProviderError> {
    Err(ProviderError::InvalidConfig(
        NATIVE_PROTON_UNAVAILABLE.to_string(),
    ))
}

/// What a build without the native Proton Drive client answers a profile
/// that asks for it.
pub const NATIVE_PROTON_UNAVAILABLE: &str =
    "This build does not include the native Proton Drive client. Switch the profile to the Proton Drive CLI, or use a build with the native client.";

/// The config every provider builder receives: the start folder with
/// `{username}` filled, once, here. A folder the user name cannot fill is
/// refused before any provider is built and so before any request. Every
/// connect that carries the folder as a parameter passes here (the window's
/// `provider_connect`, AeroCloud, the CLI and MCP); a builder never sees the
/// template, so FTP, SFTP and the native providers open the folder the user
/// name names (the WebDAV config's own fill then finds nothing to fill).
/// `connect_ftp` and `oauth2_connect` take no start folder (the window opens
/// it afterwards as an ordinary change of folder, which must stay able to
/// reach a real folder of that name), so the window's `connectStartFolder` is
/// their gate.
fn with_filled_start_folder(
    config: &ProviderConfig,
) -> Result<std::borrow::Cow<'_, ProviderConfig>, ProviderError> {
    let Some(folder) = config.initial_path.as_deref() else {
        return Ok(std::borrow::Cow::Borrowed(config));
    };
    if !folder.contains(crate::connection_manifest::USERNAME_TEMPLATE) {
        return Ok(std::borrow::Cow::Borrowed(config));
    }
    let username = config.username.as_deref().unwrap_or("");
    let filled = crate::connection_manifest::expand_username_in_path(folder, username)
        .unwrap_or_else(|_| folder.to_string());
    crate::connection_manifest::refuse_unresolved_username_template(&filled)
        .map_err(ProviderError::InvalidConfig)?;
    let mut config = config.clone();
    config.initial_path = Some(filled);
    Ok(std::borrow::Cow::Owned(config))
}

/// The error a connect ends with when the profile's start folder does not
/// open. The connect must fail: a session left at the root instead takes the
/// root for the profile's folder, and writes there. A folder that is missing,
/// or is no folder, is an `InvalidPath`, as on FTP; any other failure keeps
/// its kind, so a refused login or a dropped connection still reads as one.
pub(crate) fn start_folder_error(folder: &str, error: ProviderError) -> ProviderError {
    match error {
        ProviderError::NotFound(reason) | ProviderError::InvalidPath(reason) => {
            ProviderError::InvalidPath(format!(
                "the start folder '{folder}' could not be opened: {reason}"
            ))
        }
        other => other,
    }
}

/// What a connect whose start folder does not open must leave: the folder
/// named in an `InvalidPath`, and no connection standing at the root.
#[cfg(test)]
pub(crate) fn assert_start_folder_refused(
    outcome: &Result<(), ProviderError>,
    provider: &dyn StorageProvider,
    folder: &str,
) {
    assert!(outcome.is_err(), "{folder}: connected at the root");
    assert!(
        matches!(outcome, Err(ProviderError::InvalidPath(m))
            if m.contains(&format!("the start folder '{folder}' could not be opened"))),
        "{folder}: {outcome:?}"
    );
    assert!(!provider.is_connected(), "{folder}: left connected");
}

/// Provider factory for creating provider instances
pub struct ProviderFactory;

impl ProviderFactory {
    /// Create a new provider instance based on configuration
    pub fn create(config: &ProviderConfig) -> Result<Box<dyn StorageProvider>, ProviderError> {
        let mut filled = with_filled_start_folder(config)?;
        let built = Self::build(filled.as_ref());
        // The filled copy carries the password and every secret in `extra`
        // (key passphrases, API keys, tokens): all cleared once the provider
        // holds its own, as the callers clear theirs.
        if let std::borrow::Cow::Owned(copy) = &mut filled {
            use zeroize::Zeroize;
            copy.zeroize_password();
            for value in copy.extra.values_mut() {
                value.zeroize();
            }
        }
        built
    }

    fn build(config: &ProviderConfig) -> Result<Box<dyn StorageProvider>, ProviderError> {
        match config.provider_type {
            ProviderType::Ftp | ProviderType::Ftps => {
                let ftp_config = FtpConfig::from_provider_config(config)?;
                Ok(Box::new(FtpProvider::new(ftp_config)))
            }
            ProviderType::WebDav => {
                let webdav_config = WebDavConfig::from_provider_config(config)?;
                Ok(Box::new(WebDavProvider::new(webdav_config)?))
            }
            ProviderType::S3 => {
                let s3_config = S3Config::from_provider_config(config)?;
                Ok(Box::new(S3Provider::new(s3_config)?))
            }
            ProviderType::Sftp => {
                let sftp_config = SftpConfig::from_provider_config(config)?;
                let mut provider = SftpProvider::new(sftp_config);
                provider.set_scp_fallback(sftp::scp_fallback_allowed(config));
                Ok(Box::new(provider))
            }
            ProviderType::Scp => {
                let scp_config = SftpConfig::from_provider_config(config)?;
                Ok(Box::new(scp::provider::ScpProvider::new(scp_config)))
            }
            ProviderType::AeroCloud => {
                // AeroCloud uses FTP internally but is configured via CloudPanel
                Err(ProviderError::NotSupported(
                    "AeroCloud must be configured via the AeroCloud panel (click AeroCloud in status bar)".to_string()
                ))
            }
            ProviderType::GoogleDrive
            | ProviderType::GooglePhotos
            | ProviderType::Dropbox
            | ProviderType::OneDrive
            | ProviderType::Box
            | ProviderType::PCloud
            | ProviderType::ZohoWorkdrive => {
                // OAuth2 providers require a different initialization flow
                // Use oauth2_connect command instead
                Err(ProviderError::NotSupported(
                    "OAuth2 providers must be connected using oauth2_full_auth and oauth2_connect commands".to_string()
                ))
            }
            ProviderType::FourShared => {
                // OAuth1 provider: use fourshared_connect command
                Err(ProviderError::NotSupported(
                    "4shared must be connected using fourshared_full_auth and fourshared_connect commands".to_string()
                ))
            }
            ProviderType::Mega => {
                let mega_config = MegaConfig::from_provider_config(config)?;
                match mega_config.connection_mode {
                    MegaConnectionMode::Native => {
                        Ok(Box::new(MegaNativeProvider::new(mega_config)))
                    }
                    MegaConnectionMode::MegaCmd => Ok(Box::new(MegaCmdProvider::new(mega_config))),
                }
            }
            ProviderType::Proton => {
                let proton_config = ProtonConfig::from_provider_config(config)?;
                match proton_config.connection_mode {
                    ProtonConnectionMode::Cli => Ok(Box::new(ProtonCliProvider::new(proton_config))),
                    // Never a silent fall back to the CLI: it may be signed
                    // in to another account than the one this profile chose.
                    ProtonConnectionMode::Native => native_proton_provider(proton_config),
                }
            }
            ProviderType::Azure => {
                let azure_config = AzureConfig::from_provider_config(config)?;
                Ok(Box::new(AzureProvider::new(azure_config)))
            }
            ProviderType::Filen => {
                let filen_config = FilenConfig::from_provider_config(config)?;
                Ok(Box::new(FilenProvider::new(filen_config)))
            }
            ProviderType::Internxt => {
                let internxt_config = InternxtConfig::from_provider_config(config)?;
                Ok(Box::new(InternxtProvider::new(internxt_config)))
            }
            ProviderType::KDrive => {
                let kdrive_config = KDriveConfig::from_provider_config(config)?;
                Ok(Box::new(KDriveProvider::new(kdrive_config)))
            }
            ProviderType::Jottacloud => {
                let jotta_config = JottacloudConfig::from_provider_config(config)?;
                let mut provider = JottacloudProvider::new(jotta_config);
                // Issue #214: when the caller threaded a profile id through
                // `ProviderConfig.extra["profile_id"]` we bind the refresh
                // token to a per-profile vault key. Without it the legacy
                // singleton key is used, preserving historic behaviour.
                if let Some(pid) = config.extra.get("profile_id") {
                    if !pid.is_empty() {
                        provider = provider.with_profile_id(pid);
                    }
                }
                Ok(Box::new(provider))
            }
            ProviderType::DrimeCloud => {
                let drime_config = DrimeCloudConfig::from_provider_config(config)?;
                Ok(Box::new(DrimeCloudProvider::new(drime_config)))
            }
            ProviderType::FileLu => {
                let filelu_config = FileLuConfig::from_provider_config(config)?;
                Ok(Box::new(FileLuProvider::new(filelu_config)))
            }
            ProviderType::Koofr => {
                let koofr_config = koofr::KoofrConfig::from_provider_config(config)?;
                Ok(Box::new(KoofrProvider::new(koofr_config)))
            }
            ProviderType::OpenDrive => {
                let opendrive_config = opendrive::OpenDriveConfig::from_provider_config(config)?;
                Ok(Box::new(OpenDriveProvider::new(opendrive_config)))
            }
            ProviderType::YandexDisk => {
                let token = config.password.clone().unwrap_or_default();
                let initial_path = config.initial_path.clone();
                Ok(Box::new(YandexDiskProvider::new(token, initial_path)))
            }
            ProviderType::GitHub => {
                let gh_config = github::GitHubConfig::from_provider_config(config)?;
                Ok(Box::new(GitHubProvider::new(gh_config)?))
            }
            ProviderType::GitLab => {
                let gl_config = gitlab::GitLabConfig::from_provider_config(config)?;
                Ok(Box::new(GitLabProvider::new(gl_config)?))
            }
            ProviderType::Swift => {
                let swift_config = swift::SwiftConfig::from_provider_config(config)?;
                Ok(Box::new(SwiftProvider::new(swift_config)))
            }
            ProviderType::Immich => {
                let immich_config = immich::ImmichConfig::from_provider_config(config)?;
                Ok(Box::new(ImmichProvider::new(immich_config)))
            }
            ProviderType::Twake => {
                // Built from the sign-in blob stored as the profile password, so
                // the MCP pool, the CLI profile path and AeroCloud reach it too.
                let twake_config = twake::TwakeConfig::from_provider_config(config)?;
                Ok(Box::new(TwakeProvider::new(twake_config)))
            }
            ProviderType::ImageKit => {
                let imagekit_config = imagekit::ImageKitConfig::from_provider_config(config)?;
                Ok(Box::new(ImageKitProvider::new(imagekit_config)))
            }
            ProviderType::Uploadcare => {
                let uploadcare_config = uploadcare::UploadcareConfig::from_provider_config(config)?;
                Ok(Box::new(UploadcareProvider::new(uploadcare_config)))
            }
            ProviderType::Backblaze => {
                let b2_config = b2::B2Config::from_provider_config(config)?;
                Ok(Box::new(B2Provider::new(b2_config)))
            }
            ProviderType::Cloudinary => {
                let cloudinary_config = cloudinary::CloudinaryConfig::from_provider_config(config)?;
                Ok(Box::new(CloudinaryProvider::new(cloudinary_config)))
            }
            ProviderType::Dosya => {
                let dosya_config = dosya::DosyaConfig::from_provider_config(config)?;
                Ok(Box::new(DosyaProvider::new(dosya_config)))
            }
            // AeroMount's unlocked-vault provider is constructed directly from an
            // in-memory `ReadableVault`, never from a persisted profile config.
            ProviderType::AeroVaultMount => Err(ProviderError::InvalidConfig(
                "AeroVaultMount is not created through the provider factory".to_string(),
            )),
            ProviderType::Peer => {
                let peer_config = peer::PeerProviderConfig::from_provider_config(config)?;
                Ok(Box::new(PeerProvider::new(peer_config)))
            }
            // MTP connect is fingerprint match → mtp_open_device (PLACES or a
            // saved device profile), not ProviderFactory host+password create.
            // APPENDIX-MTP / APPENDIX-DEVICE-PROFILES.
            ProviderType::Mtp => Err(ProviderError::InvalidConfig(
                "MTP is opened via mtp_open_device / device profile match, not ProviderFactory host connect"
                    .to_string(),
            )),
            ProviderType::Local => Ok(Box::new(directory::DirectoryProvider::local(
                directory::local_root_from_config(config)?,
            ))),
        }
    }

    /// Get list of all supported provider types
    #[allow(dead_code)]
    pub fn supported_types() -> Vec<ProviderType> {
        vec![
            ProviderType::Ftp,
            ProviderType::Ftps,
            ProviderType::Sftp,
            ProviderType::Scp,
            ProviderType::WebDav,
            ProviderType::S3,
            ProviderType::AeroCloud,
            ProviderType::GoogleDrive,
            ProviderType::Dropbox,
            ProviderType::OneDrive,
            ProviderType::Mega,
            ProviderType::Proton,
            ProviderType::Box,
            ProviderType::PCloud,
            ProviderType::Azure,
            ProviderType::Filen,
            ProviderType::FourShared,
            ProviderType::ZohoWorkdrive,
            ProviderType::Internxt,
            ProviderType::Jottacloud,
            ProviderType::KDrive,
            ProviderType::DrimeCloud,
            ProviderType::FileLu,
            ProviderType::Koofr,
            ProviderType::OpenDrive,
            ProviderType::YandexDisk,
            ProviderType::GitHub,
            ProviderType::GitLab,
            ProviderType::Swift,
            ProviderType::GooglePhotos,
            ProviderType::Immich,
            ProviderType::Twake,
            ProviderType::ImageKit,
            ProviderType::Uploadcare,
            ProviderType::Backblaze,
            ProviderType::Cloudinary,
            ProviderType::Dosya,
            ProviderType::Peer,
        ]
    }
}

// =========================================================================
// Resume Download Helpers
// =========================================================================

/// The progress callback of a download. Lent as `&mut`, never `&`: the
/// callback is `Send` but not `Sync`, and a shared borrow held across an await
/// would make the download's future require `Sync` of it.
type ProgressCallback = Option<Box<dyn Fn(u64, u64) + Send>>;

/// Stream an HTTP answer into a part, tracking progress.
///
/// With `overlap`, the answer starts one byte before the part's end, and that
/// byte must be the part's last one: it is compared, never written. `Ok(false)`
/// when it differs (or the answer is empty), before anything is written.
///
/// Progress reports `(transferred_total, total_size)` where `transferred_total`
/// includes the bytes the part already held.
async fn stream_answer_to_part(
    response: reqwest::Response,
    part: &mut atomic_write::ResumableFile,
    total_size: Option<u64>,
    mut overlap: Option<u8>,
    on_progress: &mut ProgressCallback,
) -> Result<bool, ProviderError> {
    use futures_util::StreamExt;

    let mut stream = response.bytes_stream();
    let mut transferred = part.offset();

    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_http_err(|e| ProviderError::TransferFailed(e.without_url().to_string()))?;
        crate::transfer_dag::throttle::charge(
            crate::transfer_dag::governor::TransferDirection::Download,
            chunk.len() as u64,
        )
        .await;
        let mut data = &chunk[..];
        if let Some(expected) = overlap {
            let Some((&first, rest)) = data.split_first() else {
                continue;
            };
            if first != expected {
                return Ok(false);
            }
            overlap = None;
            data = rest;
        }
        let next = transferred
            .checked_add(data.len() as u64)
            .ok_or_else(|| ProviderError::TransferFailed("download size overflow".to_string()))?;
        if total_size.is_some_and(|total| next > total) {
            return Err(ProviderError::TransferFailed(
                "HTTP download exceeds the declared object size".to_string(),
            ));
        }
        part.write_all(data)
            .await
            .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;
        transferred = next;
        if let Some(progress) = on_progress {
            progress(transferred, total_size.unwrap_or(0));
        }
    }

    if overlap.is_none() && total_size.is_some_and(|total| transferred != total) {
        return Err(ProviderError::TransferFailed(format!(
            "HTTP download ended at {transferred} of {} bytes",
            total_size.unwrap()
        )));
    }
    Ok(overlap.is_none())
}

/// Finish an unsuccessful resumable attempt before returning its error. Disk
/// errors discovered here take precedence over a network/cancellation error.
async fn keep_failed_download<T>(
    part: atomic_write::ResumableFile,
    error: ProviderError,
) -> Result<T, ProviderError> {
    part.keep_for_resume()
        .await
        .map_err(ProviderError::IoError)?;
    Err(error)
}

/// A resumable HTTP download, driven by the provider that sends its requests
/// (each authenticates or signs its own): [`Self::range`] says what to ask
/// for, [`Self::accept`] judges the answer against the part on disk and
/// writes it.
///
/// A part is gone on from only when the answer shows the file is still the
/// version the part's record names (see
/// [`atomic_write::ResumableFile`]); otherwise it is started over with a
/// request for the whole file. A resume asks from the part's last byte, not
/// after it: the answer is then a `206` that carries the file's length and
/// validators even when the part already holds the whole file, where asking
/// from its end is answered `416`, which names no version. The byte asked for
/// twice must match the part's, a second check that costs one byte.
struct HttpResume {
    part: atomic_write::ResumableFile,
}

/// What [`HttpResume::accept`] made of an answer.
enum HttpResumeStep {
    /// The file is published.
    Done,
    /// The part could not be gone on from and was started over: send the
    /// request again, for the whole file this time.
    StartOver(Box<HttpResume>),
}

impl HttpResume {
    /// Open the part a download of `local_path` goes on from, if any. Out of
    /// place a part whose record names no version is started over here,
    /// before a request is spent on it.
    async fn open(
        local_path: &str,
        source: &atomic_write::ResumeSource,
    ) -> Result<Self, ProviderError> {
        let mut part = atomic_write::ResumableFile::open_resume(local_path)
            .await
            .map_err(ProviderError::IoError)?
            .bind_source(source)
            .await
            .map_err(ProviderError::IoError)?;
        let unrecorded = !part
            .recorded_source()
            .is_some_and(|recorded| recorded.pins_a_version());
        if part.offset() > 0 && !part.is_inplace() && unrecorded {
            tracing::info!(
                "partial download of {} started over: it has no record of the version it was started from",
                local_path
            );
            part = part.start_over().await.map_err(ProviderError::IoError)?;
        }
        Ok(Self { part })
    }

    /// The `Range` header to send, `None` for the whole file.
    fn range(&self) -> Option<String> {
        let offset = self.part.offset();
        (offset > 0).then(|| format!("bytes={}-", offset - 1))
    }

    /// [`Self::accept_sized`] of a file whose size is not known.
    #[cfg(test)]
    async fn accept(
        self,
        response: reqwest::Response,
        what: &str,
        on_progress: &mut ProgressCallback,
    ) -> Result<HttpResumeStep, ProviderError> {
        self.accept_sized(response, what, None, on_progress).await
    }

    /// Judge `response`, the answer to a request with [`Self::range`], and
    /// write it. `what` names the file in a not-found error. A whole file sent
    /// without its length must hold `listed` bytes, when the caller knows them.
    async fn accept_sized(
        self,
        response: reqwest::Response,
        what: &str,
        listed: Option<u64>,
        on_progress: &mut ProgressCallback,
    ) -> Result<HttpResumeStep, ProviderError> {
        use reqwest::StatusCode;

        let mut part = self.part;
        let offset = part.offset();
        let answer = multi_thread::RangeSourceFingerprint::of_answer(&response);
        match response.status() {
            StatusCode::PARTIAL_CONTENT if offset > 0 => {
                let refusal = Self::refusal(&part, &response, answer.as_ref(), offset);
                let overlap = match refusal {
                    Some(why) => Err(why),
                    None => match part.last_byte().await {
                        Ok(byte) => Ok(byte),
                        Err(e) => Err(format!("its last byte could not be read ({e})")),
                    },
                };
                let started_over = match overlap {
                    Ok(byte) => {
                        let total = answer.as_ref().map_or(0, |a| a.size());
                        let continued = match stream_answer_to_part(
                            response,
                            &mut part,
                            Some(total),
                            Some(byte),
                            on_progress,
                        )
                        .await
                        {
                            Ok(continued) => continued,
                            Err(error) => return keep_failed_download(part, error).await,
                        };
                        if continued {
                            Self::publish(part).await?;
                            return Ok(HttpResumeStep::Done);
                        }
                        "the byte asked for twice is not the one the part holds".to_string()
                    }
                    Err(why) => why,
                };
                Self::start_over(part, &started_over).await
            }
            StatusCode::RANGE_NOT_SATISFIABLE if offset > 0 => {
                Self::start_over(part, "the file is shorter than the part").await
            }
            StatusCode::OK => {
                // The whole file: asked for, or a server that ignores ranges.
                if offset > 0 {
                    part = part.start_over().await.map_err(ProviderError::IoError)?;
                }
                if let Some(answer) = answer.as_ref() {
                    part.record_source(answer).await;
                }
                let total = response.content_length().or(listed);
                if let Err(error) =
                    stream_answer_to_part(response, &mut part, total, None, on_progress).await
                {
                    return keep_failed_download(part, error).await;
                }
                Self::publish(part).await?;
                Ok(HttpResumeStep::Done)
            }
            StatusCode::NOT_FOUND => {
                let _ = part.discard().await;
                Err(ProviderError::NotFound(what.to_string()))
            }
            // Kept: the part is still good for a later attempt.
            status => {
                keep_failed_download(
                    part,
                    ProviderError::TransferFailed(format!(
                        "Download failed with status: {}",
                        status
                    )),
                )
                .await
            }
        }
    }

    /// Why the `206` cannot extend `part`, or `None` when it can.
    fn refusal(
        part: &atomic_write::ResumableFile,
        response: &reqwest::Response,
        answer: Option<&multi_thread::RangeSourceFingerprint>,
        offset: u64,
    ) -> Option<String> {
        let range = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(multi_thread::parse_content_range);
        let Some((start, end, Some(total))) = range else {
            return Some("the answer does not give a complete Content-Range".to_string());
        };
        if start != offset - 1 || total == 0 || end != total - 1 || start > end {
            return Some(
                "the server answered another range than the complete tail asked for".to_string(),
            );
        }
        if response
            .content_length()
            .is_some_and(|length| length != end - start + 1)
        {
            return Some("the response length disagrees with its Content-Range".to_string());
        }
        let Some(answer) = answer else {
            return Some("the answer does not give the file's length".to_string());
        };
        if part.is_inplace() {
            // In place the destination is the part, as the caller measured
            // it, and keeps no record: only its length is checked.
            return (offset > answer.size())
                .then(|| "the file is shorter than the part".to_string());
        }
        answer.refuses_part(part.recorded_source(), offset)
    }

    async fn start_over(
        part: atomic_write::ResumableFile,
        why: &str,
    ) -> Result<HttpResumeStep, ProviderError> {
        tracing::info!("partial download started over: {}", why);
        let part = part.start_over().await.map_err(ProviderError::IoError)?;
        Ok(HttpResumeStep::StartOver(Box::new(Self { part })))
    }

    async fn publish(part: atomic_write::ResumableFile) -> Result<(), ProviderError> {
        part.commit().await.map_err(ProviderError::IoError)
    }
}

/// Run an `HttpResume` with `send`, which sends the download request with
/// the given `Range` header (none for the whole file). At most two requests:
/// a resume, and the whole file when the part had to start over.
pub async fn resume_http_download<S, Fut>(
    local_path: &str,
    what: &str,
    source: &atomic_write::ResumeSource,
    send: S,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
) -> Result<(), ProviderError>
where
    S: Fn(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<reqwest::Response, ProviderError>>,
{
    resume_http_download_sized(local_path, what, source, None, send, on_progress).await
}

/// [`resume_http_download`] of a file the server lists with `listed` bytes: an
/// answer that does not give its length and ends at another size is an error,
/// not the file.
pub async fn resume_http_download_sized<S, Fut>(
    local_path: &str,
    what: &str,
    source: &atomic_write::ResumeSource,
    listed: Option<u64>,
    send: S,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
) -> Result<(), ProviderError>
where
    S: Fn(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<reqwest::Response, ProviderError>>,
{
    let mut on_progress = on_progress;
    let mut download = HttpResume::open(local_path, source).await?;
    loop {
        let resuming = download.range().is_some();
        let response = match send(download.range()).await {
            Ok(response) => response,
            Err(error) => return keep_failed_download(download.part, error).await,
        };
        match download
            .accept_sized(response, what, listed, &mut on_progress)
            .await?
        {
            HttpResumeStep::Done => return Ok(()),
            HttpResumeStep::StartOver(next) if resuming => download = *next,
            HttpResumeStep::StartOver(_) => {
                return Err(ProviderError::TransferFailed(
                    "a download of the whole file was answered with a part of it".to_string(),
                ))
            }
        }
    }
}

/// Perform a resumable HTTP GET download for any provider that uses reqwest
/// (see `HttpResume`).
///
/// `build_request` takes an optional `Range` header value (e.g.
/// `"bytes=12345-"`) and returns a configured `reqwest::RequestBuilder`, so
/// each provider adds its own auth headers. It may be called twice: a resume,
/// then the whole file when the part had to start over.
pub async fn http_resumable_download<F>(
    local_path: &str,
    source: &atomic_write::ResumeSource,
    build_request: F,
    on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
) -> Result<(), ProviderError>
where
    F: Fn(Option<&str>) -> reqwest::RequestBuilder,
{
    resume_http_download(
        local_path,
        local_path,
        source,
        |range| {
            let request = build_request(range.as_deref());
            async move {
                request
                    .send()
                    .await
                    // reqwest puts the URL in the text, and a presigned one
                    // carries its signature in the query.
                    .map_http_err(|e| ProviderError::NetworkError(e.without_url().to_string()))
            }
        },
        on_progress,
    )
    .await
}

/// Requested 16 of #1202, through the shared HTTP resume: a part goes on
/// only against the version it was started from.
#[cfg(test)]
mod http_resume_tests {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The file a test server holds, and the `Range` of every request.
    struct Served {
        body: Vec<u8>,
        tag: &'static str,
        ignore_ranges: bool,
        asked: Vec<Option<String>>,
        bad_range: Option<&'static str>,
        bad_body: Vec<u8>,
        chunked: bool,
    }

    fn v1() -> Vec<u8> {
        (0..1000u32).map(|i| (i % 251) as u8).collect()
    }

    /// Another version of the same length, edited in the middle: the bytes a
    /// resume asks for twice are the same as `v1`'s, so only the record can
    /// tell the two apart.
    fn v2() -> Vec<u8> {
        let mut body = v1();
        body[100..200].iter_mut().for_each(|b| *b ^= 0x55);
        body
    }

    fn served(body: Vec<u8>, tag: &'static str) -> Arc<Mutex<Served>> {
        Arc::new(Mutex::new(Served {
            body,
            tag,
            ignore_ranges: false,
            asked: Vec::new(),
            bad_range: None,
            bad_body: Vec::new(),
            chunked: false,
        }))
    }

    /// Answer `bytes=<start>-` with a 206 (416 past the end), anything else
    /// with the whole file, always with the file's entity tag.
    async fn serve(state: Arc<Mutex<Served>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&request).to_string();
                    let range = text.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("range")
                            .then(|| value.trim().to_string())
                    });
                    let (head, body) = {
                        let mut state = state.lock().unwrap();
                        state.asked.push(range.clone());
                        let len = state.body.len();
                        let start =
                            range
                                .as_deref()
                                .filter(|_| !state.ignore_ranges)
                                .and_then(|r| {
                                    r.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok()
                                });
                        let (status, body) = if let Some(range) = state.bad_range {
                            (
                                format!("206 Partial Content\r\nContent-Range: {range}"),
                                state.bad_body.clone(),
                            )
                        } else {
                            match start {
                                Some(start) if start >= len => (
                                    format!(
                                        "416 Range Not Satisfiable\r\nContent-Range: bytes */{len}"
                                    ),
                                    Vec::new(),
                                ),
                                Some(start) => (
                                    format!(
                                    "206 Partial Content\r\nContent-Range: bytes {start}-{}/{len}",
                                    len - 1
                                ),
                                    state.body[start..].to_vec(),
                                ),
                                None => ("200 OK".to_string(), state.body.clone()),
                            }
                        };
                        let (length, body) = if state.chunked {
                            let mut framed = format!("{:x}\r\n", body.len()).into_bytes();
                            framed.extend_from_slice(&body);
                            framed.extend_from_slice(b"\r\n0\r\n\r\n");
                            ("Transfer-Encoding: chunked".to_string(), framed)
                        } else {
                            (format!("Content-Length: {}", body.len()), body)
                        };
                        (
                            format!(
                                "HTTP/1.1 {status}\r\n{length}\r\nETag: {}\r\nLast-Modified: Wed, 15 Oct 2026 10:00:00 GMT\r\nConnection: close\r\n\r\n",
                                state.tag
                            ),
                            body,
                        )
                    };
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        format!("http://{addr}/f.bin")
    }

    async fn download(url: &str, local: &str) -> Result<(), ProviderError> {
        let client = reqwest::Client::new();
        http_resumable_download(
            local,
            &atomic_write::ResumeSource::new("test", url, "account", "/f.bin"),
            |range| {
                let request = client.get(url);
                match range {
                    Some(range) => request.header("Range", range),
                    None => request,
                }
            },
            None,
        )
        .await
    }

    /// Leave behind what an interrupted download of the file the server
    /// holds now leaves: `bytes`, recorded as that version.
    async fn leave_part(state: &Arc<Mutex<Served>>, url: &str, local: &str, bytes: &[u8]) {
        let answer = reqwest::get(url).await.unwrap();
        let version = multi_thread::RangeSourceFingerprint::of_answer(&answer).unwrap();
        drop(answer);
        state.lock().unwrap().asked.clear();
        let mut part = atomic_write::ResumableFile::open_fresh(local)
            .await
            .unwrap()
            .bind_source(&atomic_write::ResumeSource::new(
                "test", url, "account", "/f.bin",
            ))
            .await
            .unwrap();
        part.record_source(&version).await;
        part.write_all(bytes).await.unwrap();
        part.file_mut().flush().await.unwrap();
    }

    struct Case {
        dir: tempfile::TempDir,
        state: Arc<Mutex<Served>>,
        url: String,
    }

    impl Case {
        async fn new() -> Self {
            let state = served(v1(), "\"v1\"");
            let url = serve(Arc::clone(&state)).await;
            Self {
                dir: tempfile::tempdir().unwrap(),
                state,
                url,
            }
        }

        fn local(&self) -> String {
            self.dir.path().join("f.bin").to_str().unwrap().to_string()
        }

        async fn leave_part(&self, bytes: &[u8]) {
            leave_part(&self.state, &self.url, &self.local(), bytes).await;
        }

        fn replace(&self, body: Vec<u8>, tag: &'static str) {
            let mut state = self.state.lock().unwrap();
            state.body = body;
            state.tag = tag;
        }

        /// Download, and tell what was asked and what landed.
        async fn run(&self) -> (Vec<Option<String>>, Vec<u8>) {
            download(&self.url, &self.local()).await.unwrap();
            let local = self.local();
            assert!(
                !Path::new(&format!("{local}.aerotmp")).exists(),
                "the part outlived the download"
            );
            assert!(
                !Path::new(&format!("{local}.aerosrctmp")).exists(),
                "the record outlived the download"
            );
            let asked = std::mem::take(&mut self.state.lock().unwrap().asked);
            (asked, std::fs::read(local).unwrap())
        }
    }

    fn asked(ranges: &[Option<&str>]) -> Vec<Option<String>> {
        ranges.iter().map(|r| r.map(str::to_string)).collect()
    }

    #[tokio::test]
    async fn a_part_of_the_same_version_goes_on_from_its_last_byte() {
        let case = Case::new().await;
        case.leave_part(&v1()[..400]).await;
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[Some("bytes=399-")]));
        assert!(landed == v1(), "a wrong file landed");
    }

    #[tokio::test]
    async fn a_partial_response_never_publishes_a_short_or_oversized_object() {
        let mut oversized = v1()[399..].to_vec();
        oversized.extend_from_slice(b"extra");
        for (range, body, chunked) in [
            ("bytes 399-499/1000", v1()[399..500].to_vec(), false),
            ("bytes 399-1001/1000", oversized.clone(), false),
            ("bytes 399-999/1000", v1()[399..500].to_vec(), false),
            ("bytes 399-999/1000", v1()[399..500].to_vec(), true),
            ("bytes 399-999/1000", oversized, true),
        ] {
            let case = Case::new().await;
            case.leave_part(&v1()[..400]).await;
            std::fs::write(case.local(), b"old destination").unwrap();
            {
                let mut state = case.state.lock().unwrap();
                state.bad_range = Some(range);
                state.bad_body = body;
                state.chunked = chunked;
            }
            assert!(
                download(&case.url, &case.local()).await.is_err(),
                "{range}, chunked={chunked}"
            );
            assert_eq!(std::fs::read(case.local()).unwrap(), b"old destination");
        }
    }

    /// A presigned URL is a credential: a failed request must not put it in
    /// the error, which ends in logs and on screen.
    #[tokio::test]
    async fn a_failed_request_keeps_the_presigned_url_out_of_the_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f.bin");
        let url = format!("http://{addr}/f.bin?X-Amz-Signature=secret");
        let said = download(&url, local.to_str().unwrap())
            .await
            .unwrap_err()
            .to_string();
        assert!(!said.contains("secret"), "{said}");
        assert!(!said.contains("f.bin?"), "{said}");
    }

    #[tokio::test]
    async fn another_http_endpoint_cannot_resume_a_same_tagged_part() {
        let first = Case::new().await;
        let second = Case::new().await;
        first.leave_part(&v1()[..400]).await;
        second.replace(v2(), "\"v1\"");
        download(&second.url, &first.local()).await.unwrap();
        assert_eq!(second.state.lock().unwrap().asked, asked(&[None]));
        assert_eq!(std::fs::read(first.local()).unwrap(), v2());
    }

    #[tokio::test]
    async fn a_part_of_a_replaced_file_starts_over() {
        let case = Case::new().await;
        case.leave_part(&v1()[..400]).await;
        case.replace(v2(), "\"v2\"");
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[Some("bytes=399-"), None]));
        assert!(landed == v2(), "two versions were joined");
    }

    /// The case found first: a part already as long as the file was
    /// published without a byte read, even when the file had been replaced.
    #[tokio::test]
    async fn a_whole_part_is_published_only_for_its_own_version() {
        let case = Case::new().await;
        case.leave_part(&v1()).await;
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[Some("bytes=999-")]));
        assert!(landed == v1(), "a wrong file landed");

        case.leave_part(&v1()).await;
        case.replace(v2(), "\"v2\"");
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[Some("bytes=999-"), None]));
        assert!(landed == v2(), "the old version was published");
    }

    #[tokio::test]
    async fn a_part_with_no_record_is_not_asked_about() {
        let case = Case::new().await;
        std::fs::write(format!("{}.aerotmp", case.local()), &v2()[..400]).unwrap();
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[None]));
        assert!(landed == v1(), "a wrong file landed");
    }

    /// The byte asked for twice is a second check, independent of the
    /// record: a part whose bytes are not the version its record names.
    #[tokio::test]
    async fn a_part_whose_last_byte_differs_starts_over() {
        let case = Case::new().await;
        let mut wrong = v1()[..400].to_vec();
        wrong[399] ^= 0xff;
        case.leave_part(&wrong).await;
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[Some("bytes=399-"), None]));
        assert!(landed == v1(), "a wrong file landed");
    }

    #[tokio::test]
    async fn a_file_shorter_than_the_part_starts_it_over() {
        let case = Case::new().await;
        case.leave_part(&v1()[..400]).await;
        case.replace(v2()[..300].to_vec(), "\"v3\"");
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[Some("bytes=399-"), None]));
        assert!(landed[..] == v2()[..300], "a wrong file landed");
    }

    #[tokio::test]
    async fn a_server_that_ignores_ranges_rewrites_the_part_whole() {
        let case = Case::new().await;
        case.leave_part(&v1()[..400]).await;
        case.state.lock().unwrap().ignore_ranges = true;
        let (requests, landed) = case.run().await;
        assert_eq!(requests, asked(&[Some("bytes=399-")]));
        assert!(landed == v1(), "a wrong file landed");
    }
}

#[cfg(test)]
mod tests {
    /// The abandoned-upload age gate `cleanup` shares: only a start time
    /// that is known, not negative and not in the future, and at least
    /// `min_age_secs` old (`>=`, an upload exactly at the threshold counts),
    /// makes an upload eligible for cancel.
    #[test]
    fn abandoned_upload_is_stale_needs_a_known_age_past_the_threshold() {
        use super::abandoned_upload_is_stale;
        let now = 1_800_000_000_000i64; // millis
        let hour_ms = 60 * 60 * 1000;
        // Known and older than the threshold: stale.
        assert!(abandoned_upload_is_stale(
            Some(now - 25 * hour_ms),
            now,
            24 * 60 * 60
        ));
        // Known and recent: kept.
        assert!(!abandoned_upload_is_stale(
            Some(now - hour_ms),
            now,
            24 * 60 * 60
        ));
        // Exactly at the threshold counts as stale (>=).
        assert!(abandoned_upload_is_stale(
            Some(now - 24 * hour_ms),
            now,
            24 * 60 * 60
        ));
        // Unknown start time: reported, never cancelled.
        assert!(!abandoned_upload_is_stale(None, now, 24 * 60 * 60));
        // Negative and future timestamps never stale.
        assert!(!abandoned_upload_is_stale(Some(-1), now, 0));
        assert!(!abandoned_upload_is_stale(Some(now + hour_ms), now, 0));
        // A zero threshold still needs a known, non-future start.
        assert!(abandoned_upload_is_stale(Some(now), now, 0));
        assert!(!abandoned_upload_is_stale(None, now, 0));
    }

    /// A start folder the user name cannot fill is refused by the factory for
    /// every family, before a provider exists (so no request can be sent); a
    /// folder the user name fills, or one with no template, still builds.
    #[test]
    fn the_factory_refuses_a_start_folder_the_user_name_cannot_fill() {
        use super::{ProviderConfig, ProviderError, ProviderFactory, ProviderType};
        let config = |provider_type: ProviderType, user: &str, folder: &str| ProviderConfig {
            name: "template".into(),
            provider_type,
            host: "files.example.test".into(),
            port: None,
            username: Some(user.into()),
            password: Some("pw".into()),
            initial_path: Some(folder.into()),
            extra: std::collections::HashMap::from([
                ("bucket".to_string(), "b".to_string()),
                ("region".to_string(), "us-east-1".to_string()),
            ]),
        };
        let families = [
            ProviderType::Ftp,
            ProviderType::Sftp,
            ProviderType::S3,
            ProviderType::GoogleDrive,
            ProviderType::WebDav,
        ];
        for family in families {
            for user in ["", "   ", "{username}", "a/b", ".."] {
                match ProviderFactory::create(&config(family, user, "/files/{username}/")) {
                    Err(ProviderError::InvalidConfig(message)) => assert_eq!(
                        message,
                        crate::connection_manifest::USERNAME_TEMPLATE_UNRESOLVED,
                        "{family:?} {user:?}"
                    ),
                    Err(other) => panic!("{family:?} {user:?}: refused as {other:?}"),
                    Ok(_) => panic!("{family:?} {user:?}: built with an unresolved start folder"),
                }
            }
        }
        // The gate refuses only what cannot be filled, and every builder gets
        // the filled folder: a builder that does not fill it itself (FTP, SFTP,
        // S3, the native providers) would open a folder named after the
        // placeholder.
        for family in families {
            let raw = config(family, "alice ", "/files/{username}/docs");
            let filled = super::with_filled_start_folder(&raw).unwrap();
            assert_eq!(
                filled.initial_path.as_deref(),
                Some("/files/alice /docs"),
                "{family:?}"
            );
            let plain = config(family, "alice", "/files/alice/");
            assert!(matches!(
                super::with_filled_start_folder(&plain).unwrap(),
                std::borrow::Cow::Borrowed(_)
            ));
        }
        let ftp = config(ProviderType::Ftp, "alice", "/files/{username}/");
        let filled = super::with_filled_start_folder(&ftp).unwrap();
        assert_eq!(
            super::FtpConfig::from_provider_config(&filled)
                .unwrap()
                .initial_path
                .as_deref(),
            Some("/files/alice/")
        );
        assert!(ProviderFactory::create(&ftp).is_ok());
        let dav = config(
            ProviderType::WebDav,
            "alice",
            "/remote.php/dav/files/{username}/",
        );
        let filled = super::with_filled_start_folder(&dav).unwrap();
        assert_eq!(
            super::WebDavConfig::from_provider_config(&filled)
                .unwrap()
                .initial_path
                .as_deref(),
            Some("/remote.php/dav/files/alice/")
        );
        assert!(ProviderFactory::create(&dav).is_ok());
        // `create` hands every builder the filled copy: a provider built from
        // the caller's config would open the template (FTP's own config does
        // not fill it), and that is not visible from outside the provider.
        let source = include_str!("mod.rs");
        let start = source
            .find("pub fn create(config: &ProviderConfig)")
            .unwrap();
        let body = &source[start..start + source[start..].find("fn build(").unwrap()];
        assert_eq!(body.matches("Self::build(").count(), 1, "{body}");
        assert!(body.contains("Self::build(filled.as_ref())"), "{body}");
        // The copy carries the password and the secrets in `extra`: it never
        // leaves `create`, and both are cleared after the build whatever its
        // outcome (the build's result is held, not returned early with `?`).
        let code: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(code.matches("filled").count(), 4, "{code}");
        assert!(!code.contains("Self::build(filled.as_ref())?"), "{code}");
        assert!(
            !code.contains("return"),
            "an early return skips the clearing: {code}"
        );
        assert!(code.contains("copy.zeroize_password();"), "{code}");
        assert!(
            code.contains("for value in copy.extra.values_mut()"),
            "{code}"
        );
        assert!(
            code.trim_end().ends_with("built\n    }") || code.contains("        built\n"),
            "{code}"
        );
    }

    #[test]
    fn a_local_date_reads_in_whole_seconds_in_rfc3339() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        let file = std::fs::File::create(&path).unwrap();
        let date = std::time::UNIX_EPOCH + std::time::Duration::new(1_614_834_367, 500_000_000);
        file.set_modified(date).unwrap();
        drop(file);
        assert_eq!(
            local_modified_rfc3339(path.to_str().unwrap()).as_deref(),
            Some("2021-03-04T05:06:07Z")
        );
        assert_eq!(local_modified_rfc3339("/no/such/file"), None);

        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH - std::time::Duration::from_secs(86_400))
            .unwrap();
        drop(file);
        assert_eq!(
            local_modified_rfc3339(path.to_str().unwrap()).as_deref(),
            Some("1969-12-31T00:00:00Z")
        );
    }

    use super::*;

    #[test]
    fn test_provider_factory_supported_types() {
        let types = ProviderFactory::supported_types();
        assert!(types.contains(&ProviderType::Ftp));
        assert!(types.contains(&ProviderType::Scp));
        assert!(types
            .windows(2)
            .any(|pair| pair == [ProviderType::Sftp, ProviderType::Scp]));
        assert!(types.contains(&ProviderType::WebDav));
        assert!(types.contains(&ProviderType::S3));
    }

    #[test]
    fn unescape_xml_entities_decodes_standard_entities() {
        assert_eq!(
            unescape_xml_entities("The key &apos;abc123&apos; is not valid"),
            "The key 'abc123' is not valid"
        );
        assert_eq!(unescape_xml_entities("a &amp; b"), "a & b");
        assert_eq!(unescape_xml_entities("&lt;tag&gt;"), "<tag>");
        assert_eq!(unescape_xml_entities("say &quot;hi&quot;"), "say \"hi\"");
        assert_eq!(unescape_xml_entities("&#39;x&#39;"), "'x'");
        // Any numeric reference, zero padded or not, decimal or hexadecimal.
        assert_eq!(unescape_xml_entities("&#034;a&#x0022;b&#X22;"), "\"a\"b\"");
        // One pass, as XML: a twice-escaped quote decodes once.
        assert_eq!(unescape_xml_entities("&amp;quot;"), "&quot;");
        assert_eq!(
            fully_unescaped("&amp;quot;x&amp;#034;").as_deref(),
            Some("\"x\"")
        );
        // Any number of leading zeros, and any number of layers.
        assert_eq!(
            unescape_xml_entities("&#00000000034;&#x000000000022;"),
            "\"\""
        );
        // More layers than four, up to the bound; past it, nothing.
        let layered = |layers: usize| format!("&{}quot;", "amp;".repeat(layers - 1));
        assert_eq!(fully_unescaped(&layered(7)).as_deref(), Some("\""));
        assert_eq!(
            fully_unescaped(&layered(ESCAPE_LAYERS_DECODED)).as_deref(),
            Some("\"")
        );
        assert_eq!(fully_unescaped(&layered(ESCAPE_LAYERS_DECODED + 1)), None);
        let deep = format!("key=&{}quot;AIzaLAYER", "amp;".repeat(40));
        assert_eq!(sanitize_api_error(&deep), deeply_escaped_reply(deep.len()));
        // Past the last code point: no character, kept as written.
        assert_eq!(unescape_xml_entities("&#99999999999;"), "&#99999999999;");
        // A control character stays encoded; an unknown name is kept.
        assert_eq!(
            unescape_xml_entities("&#27;[31m &nbsp;"),
            "&#27;[31m &nbsp;"
        );
        // No ampersand: returns input unchanged (no-op for plain/JSON errors).
        assert_eq!(unescape_xml_entities("plain error"), "plain error");
    }

    #[test]
    fn sanitize_api_error_unescapes_s3_message() {
        // F-011: an S3 <Message> with XML entities lands in a JSON error field
        // as raw UTF-8, not &apos;.
        let out = sanitize_api_error("The key &apos;003d90ca&apos; is not valid");
        assert_eq!(out, "The key '003d90ca' is not valid");
        assert!(!out.contains("&apos;"));
    }

    /// An expiry no date holds is an error, never "no expiry": a provider
    /// that read it as none made a permanent link. A plain one is the whole
    /// second it ends on.
    #[test]
    fn a_share_expiry_no_date_holds_is_refused() {
        // `checked` counts from the clock.
        let now = chrono::Utc::now();
        // The last one has a date, and none an hour later.
        let last = chrono::DateTime::<chrono::Utc>::MAX_UTC - now;
        let last = last.num_seconds() as u64 - 3_600;
        for secs in [u64::MAX, i64::MAX as u64, 300_000_000_000_000, last] {
            assert!(
                matches!(
                    share_link_deadline(now, secs),
                    Err(ProviderError::InvalidConfig(_))
                ),
                "{secs}"
            );
            assert!(ShareLinkOptions {
                expires_in_secs: Some(secs),
                ..Default::default()
            }
            .checked(&all_options())
            .is_err());
        }
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        assert_eq!(
            share_link_deadline(now, 3600).unwrap().timestamp(),
            1_800_003_600
        );
        assert!(ShareLinkOptions::default().checked(&all_options()).is_ok());
        // An empty password is none, also where there are no passwords.
        let empty = ShareLinkOptions {
            password: Some(String::new()),
            ..Default::default()
        };
        assert!(empty.checked(&ShareLinkCapabilities::default()).is_ok());
    }

    fn all_options() -> ShareLinkCapabilities {
        ShareLinkCapabilities {
            supports_expiration: true,
            supports_password: true,
            supports_permissions: true,
            available_permissions: vec!["view".into(), "edit".into()],
            ..Default::default()
        }
    }

    /// A folder row of an object store gets no share link: the link would
    /// sign the object of the same name. The refusal is the command's own,
    /// whatever the file list offers, and the file list hides the item for
    /// the same providers.
    #[test]
    fn a_folder_row_gets_no_link_where_a_link_opens_one_file() {
        for provider in [
            ProviderType::S3,
            ProviderType::Backblaze,
            ProviderType::Azure,
        ] {
            let refusal = folder_share_link_refusal(provider, "/reports", true)
                .unwrap_or_else(|| panic!("{provider:?}: a folder row was not refused"));
            assert!(refusal.starts_with("/reports: "), "{refusal}");
            assert_eq!(folder_share_link_refusal(provider, "/reports", false), None);
        }
        for provider in [
            ProviderType::Dropbox,
            ProviderType::GoogleDrive,
            ProviderType::OneDrive,
            ProviderType::Box,
            ProviderType::Mega,
        ] {
            assert_eq!(folder_share_link_refusal(provider, "/reports", true), None);
        }
        let command = include_str!("../provider_commands.rs");
        let body = &command[command
            .find("pub async fn provider_create_share_link(")
            .expect("the share-link command")..];
        let body = &body[..body.find("\n}\n").expect("the end of the command")];
        // The refusal is a live call on the row's own type, made before the
        // provider is asked for a link.
        let call = "folder_share_link_refusal(provider.provider_type(), &path, is_dir)";
        let refused_at = body
            .lines()
            .position(|line| {
                line.trim_start()
                    .starts_with(&format!("crate::providers::{call}"))
            })
            .expect("provider_create_share_link must refuse a folder row itself");
        let created_at = body
            .lines()
            .position(|line| line.contains(".create_share_link(&path"))
            .expect("the provider call");
        assert!(body.contains("is_dir: bool,") && refused_at < created_at);
        assert!(
            include_str!("../../../src/types.ts")
                .contains(r#"!["s3", "backblaze", "azure"].includes(type)"#),
            "sharesFoldersByLink in src/types.ts must name the providers folder_share_link_refusal refuses"
        );
    }

    /// An option the provider does not declare is refused before it is
    /// sent, never dropped: dropped, it made an open, permanent link of one
    /// asked to be restricted. Plain view access needs no declaration.
    #[test]
    fn a_share_option_the_provider_cannot_honour_is_refused() {
        let none = ShareLinkCapabilities::default();
        let asks = [
            ShareLinkOptions {
                expires_in_secs: Some(3600),
                ..Default::default()
            },
            ShareLinkOptions {
                password: Some("Chosen-pw42".into()),
                ..Default::default()
            },
            ShareLinkOptions {
                permissions: Some("edit".into()),
                ..Default::default()
            },
        ];
        for ask in asks {
            assert!(
                matches!(
                    ask.clone().checked(&none),
                    Err(ProviderError::NotSupported(_))
                ),
                "{ask:?}"
            );
            assert!(ask.clone().checked(&all_options()).is_ok(), "{ask:?}");
        }
        // An access level the provider lists none of is refused too.
        let comment = ShareLinkOptions {
            permissions: Some("comment".into()),
            ..Default::default()
        };
        assert!(comment.checked(&all_options()).is_err());
        for plain in [
            ShareLinkOptions::default(),
            ShareLinkOptions {
                permissions: Some("view".into()),
                ..Default::default()
            },
        ] {
            assert!(plain.checked(&none).is_ok());
        }
    }

    /// A password that reads as a number is withheld when the reply echoes
    /// it as a bare JSON number, whose float form is spelled otherwise
    /// (`1e20`), as well as quoted; the rest of the reply stays readable.
    #[test]
    fn a_numeric_password_echoed_as_a_number_is_withheld() {
        let sent = vec!["100000000000000000000".to_string()];
        for body in [
            r#"{"code":"bad_password","password":100000000000000000000}"#,
            r#"{"code":"bad_password","password":"100000000000000000000"}"#,
            r#"{"code":"bad_password","password":1e20}"#,
        ] {
            let shown = json_reply_without_sent_values(body, &sent).unwrap();
            let reply: serde_json::Value = serde_json::from_str(&shown).unwrap();
            // serde_json prints the float `1e+20`: no spelling of it is left.
            assert_eq!(reply["password"], "[REDACTED]", "{body}: {shown}");
            assert_eq!(reply["code"], "bad_password", "{shown}");
        }
        // A number not sent is still shown.
        let shown = json_reply_without_sent_values(r#"{"retry":30}"#, &sent).unwrap();
        assert!(shown.contains("30"), "{shown}");
    }

    /// A sent value is found in every spelling of its reflection: percent
    /// escapes in either case, any mix of encoded and raw characters, and a
    /// value holding a literal entity against
    /// its decoded echo. A short value is left alone.
    #[test]
    fn a_sent_value_is_redacted_in_every_spelling() {
        let sent = vec!["FQoGZXIvYXdzE+sent/token==".to_string()];
        for echo in [
            "FQoGZXIvYXdzE+sent/token==",
            "FQoGZXIvYXdzE%2Bsent%2Ftoken%3D%3D",
            "FQoGZXIvYXdzE%2bsent%2ftoken%3d%3d",
            "FQoGZXIvYXdzE%2Bsent%2ftoken%3D%3d",
            // A URL builder that keeps `/` and encodes the rest of a segment.
            "FQoGZXIvYXdzE%2Bsent/token%3D%3D",
            "FQoGZXIvYXdzE+sent%2Ftoken==",
            "FQoGZXIvYXdzE%2bsent/token=%3d",
        ] {
            assert_eq!(
                without_sent_values(&format!("token [{echo}] expired"), &sent).as_deref(),
                Some("token [[REDACTED]] expired")
            );
        }
        let entity = vec!["opaque&amp;token42".to_string()];
        let echoed = fully_unescaped("token opaque&amp;amp;token42 expired").unwrap();
        assert_eq!(
            without_sent_values(&echoed, &entity).as_deref(),
            Some("token [REDACTED] expired")
        );
        // A short value is not cut out: text holding it, in any spelling,
        // is not shown; text without it is.
        let short = vec!["p@ss w7".to_string()];
        for echo in ["code p@ss w7", "code p%40ss%20w7", "code xp@ss w7y"] {
            assert_eq!(without_sent_values(echo, &short), None, "{echo}");
        }
        assert_eq!(
            without_sent_values("code accepted", &short).as_deref(),
            Some("code accepted")
        );
    }

    /// A JSON reply echoing a sent value with an optional escape (`\/`,
    /// `\u0061`) or with the escape JSON requires (`\"`) shows the value as
    /// `[REDACTED]`; a string holding a short value is replaced whole, and
    /// text that is not JSON holding one is not shown.
    #[test]
    fn a_sent_value_echoed_in_json_is_redacted_in_every_escape() {
        let sent = vec!["a/b\"c-secret".to_string()];
        for body in [
            r#"{"message":"Invalid value 'a/b\"c-secret'."}"#,
            r#"{"message":"Invalid value 'a\/b\"c-secret'."}"#,
            r#"{"message":"Invalid value '\u0061\/b\u0022c-secret'."}"#,
        ] {
            let shown = json_reply_without_sent_values(body, &sent).expect("shown");
            assert!(!shown.contains("secret"), "{body}: {shown}");
            assert!(shown.contains("Invalid value '[REDACTED]'"), "{shown}");
        }
        // An entity the sanitizer decodes afterwards cannot bring it back.
        let entity = json_reply_without_sent_values(
            r#"{"message":"Invalid value 'a&#47;b&quot;c-secret'."}"#,
            &sent,
        )
        .expect("shown");
        assert!(!sanitize_api_error(&entity).contains("secret"), "{entity}");
        // A backslash behind an entity is still an escape: in a string it
        // goes whole, in text the reply is not shown.
        let shown = json_reply_without_sent_values(
            r#"{"reason":"bad","message":"refused a/b&#92;u0022c-secret"}"#,
            &sent,
        )
        .expect("shown");
        assert!(!sanitize_api_error(&shown).contains("secret"), "{shown}");
        assert!(shown.contains("\"reason\":\"bad\""), "{shown}");
        assert_eq!(
            json_reply_without_sent_values("refused a/b&#92;u0022c-secret", &sent),
            None
        );
        // A sent value echoed as a bare scalar, anywhere; others stay.
        let scalars = vec!["true".to_string(), "null".to_string()];
        let shown = json_reply_without_sent_values(
            r#"{"password":true,"list":[null,1],"other":false}"#,
            &scalars,
        )
        .map(|shown| serde_json::from_str::<serde_json::Value>(&shown).unwrap());
        assert_eq!(
            shown,
            Some(
                serde_json::json!({"password": "[REDACTED]", "list": ["[REDACTED]", 1], "other": false})
            )
        );
        assert_eq!(
            json_reply_without_sent_values("true", &scalars).as_deref(),
            Some("\"[REDACTED]\"")
        );
        // JSON cut short with an escape: not shown.
        assert_eq!(
            json_reply_without_sent_values(r#"{"message":"Invalid value 'a\/b\"c-secret'"#, &sent),
            None
        );
        // Not JSON: taken as text.
        assert_eq!(
            json_reply_without_sent_values("refused a/b\"c-secret", &sent).as_deref(),
            Some("refused [REDACTED]")
        );
        // A short value is not cut out of its string: the string goes, the
        // rest of the reply stays.
        let short = vec!["p/w".to_string()];
        assert_eq!(
            json_reply_without_sent_values(
                r#"{"reason":"invalid_parameter","message":"bad 'p\/w'","p\/w":1}"#,
                &short
            )
            .map(|shown| serde_json::from_str::<serde_json::Value>(&shown).unwrap()),
            Some(
                serde_json::json!({"reason": "invalid_parameter", "message": "[REDACTED]", "[REDACTED]": 1})
            )
        );
        assert_eq!(
            json_reply_without_sent_values("not json: p/w", &short),
            None
        );
    }

    /// A parameter behind a twice-escaped `&` is still a parameter: the
    /// scrub runs on the fully decoded text.
    #[test]
    fn sanitize_api_error_scrubs_behind_a_twice_escaped_separator() {
        for body in [
            "rejected https://api.example/v1?a=1&amp;amp;key=AIzaSyTWICE000",
            "rejected https://api.example/v1?a=1&amp;#038;key=AIzaSyTWICE000",
        ] {
            let out = sanitize_api_error(body);
            assert!(!out.contains("AIzaSyTWICE000"), "{out}");
            assert!(out.contains("[REDACTED]"), "{out}");
        }
    }

    /// Row 4: an over-long first line is clipped near the 200-char cap with an
    /// ellipsis (defence against multi-KB provider error bodies in the UI/log).
    #[test]
    fn sanitize_api_error_truncates_long_first_line() {
        let long = format!("ERR {}", "x".repeat(300));
        let out = sanitize_api_error(&long);
        assert!(out.starts_with("ERR "));
        assert!(out.ends_with("..."), "over-long line gets an ellipsis");
        assert!(
            out.len() <= 210,
            "clipped near the 200-char cap, got {}",
            out.len()
        );
    }

    /// A change sent with no precondition whose answer did not come is
    /// applied as far as a retry goes; a refusal of its own stays what it
    /// was.
    #[test]
    fn a_sent_change_without_an_answer_is_applied() {
        for e in [
            ProviderError::Timeout,
            ProviderError::ConnectionLost("reset".into()),
            ProviderError::NetworkError("broken".into()),
            ProviderError::ConnectionFailed("ended".into()),
        ] {
            assert!(was_applied(&sent_change_unconfirmed(
                e,
                "the restore of /a"
            )));
        }
        for e in [
            ProviderError::NotFound("/a".into()),
            ProviderError::PermissionDenied("no".into()),
        ] {
            assert!(!was_applied(&sent_change_unconfirmed(
                e,
                "the restore of /a"
            )));
        }
    }

    /// A reply of the wrong JSON type is shown by its category and position
    /// only, from serde and from reqwest's `json()`: serde's own text quotes
    /// the rejected value, here an echoed request URL with its key.
    #[tokio::test]
    async fn a_reply_of_the_wrong_json_type_is_shown_by_position_only() {
        #[derive(Debug, serde::Deserialize)]
        struct Sized {
            #[allow(dead_code)]
            size: u64,
        }
        let reply = r#"{"size":"GET /api/list?key=ECHO-SECRET-1"}"#;
        let parsed = serde_json::from_str::<Sized>(reply).unwrap_err();
        assert!(parsed.to_string().contains("ECHO-SECRET-1"), "{parsed}");
        let shown = json_parse_error(&parsed);
        assert!(shown.contains("line 1"), "{shown}");
        assert!(!shown.contains("ECHO-SECRET-1"), "{shown}");

        // reqwest's text for a body that is not the JSON expected names no
        // value, and its cause is shown by position only.
        let decoded = reqwest::Response::from(http::Response::new(reply.to_string()))
            .json::<Sized>()
            .await
            .unwrap_err();
        assert!(!decoded.to_string().contains("ECHO-SECRET-1"), "{decoded}");
        let cause = json_decode_error(&decoded).expect("a serde cause");
        assert!(
            cause.contains("line 1") && !cause.contains("ECHO-SECRET-1"),
            "{cause}"
        );
    }

    /// Every JSON parse of a reply in the providers this guard reads shows
    /// its error through [`json_parse_error`] only: a `map_err` that formats
    /// the serde error itself, or `.to_string()` of it, would quote the value
    /// it rejected. Decodes of AeroFTP's own handles and receipts are
    /// exempt: their text is not a server reply.
    #[test]
    fn every_reply_parse_error_is_shown_by_its_position_only() {
        let sources = [
            ("b2.rs", include_str!("b2.rs")),
            ("box_provider.rs", include_str!("box_provider.rs")),
            ("drime_cloud.rs", include_str!("drime_cloud.rs")),
            ("dropbox.rs", include_str!("dropbox.rs")),
            ("filelu.rs", include_str!("filelu.rs")),
            ("google_drive.rs", include_str!("google_drive.rs")),
            ("kdrive.rs", include_str!("kdrive.rs")),
            ("koofr.rs", include_str!("koofr.rs")),
            ("onedrive.rs", include_str!("onedrive.rs")),
            ("webdav.rs", include_str!("webdav.rs")),
            ("zoho_workdrive.rs", include_str!("zoho_workdrive.rs")),
        ];
        let mut offenders = Vec::new();
        for (file, source) in sources {
            let production = source
                .find("\n#[cfg(test)]\nmod tests")
                .map_or(source, |end| &source[..end]);
            for (at, _) in production.match_indices("serde_json::from_") {
                let after = &production[at..];
                let Some(start) = after.find(".map_err(|") else {
                    continue;
                };
                // The map_err of this parse, not of a later call.
                if after[..start].matches(';').count() > 0 {
                    continue;
                }
                let closure = &after[start + ".map_err(|".len()..];
                let var = &closure[..closure.find('|').unwrap_or(0)];
                let mut depth = 1;
                let end = closure
                    .char_indices()
                    .find(|&(_, c)| {
                        match c {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            _ => {}
                        }
                        depth == 0
                    })
                    .map_or(closure.len(), |(i, _)| i);
                let body = &closure[var.len() + 1..end];
                if body.contains("handle") || body.contains("receipt") {
                    continue;
                }
                if var == "_" {
                    continue;
                }
                // The category and position, which quote nothing.
                let mut stripped = body.replace(&format!("json_parse_error(&{var})"), "");
                for part in ["classify()", "line()", "column()"] {
                    stripped = stripped.replace(&format!("{var}.{part}"), "");
                }
                let shown = ["(", " ", ",", "{"].iter().any(|before| {
                    [")", ",", "}", "."]
                        .iter()
                        .any(|after| stripped.contains(&format!("{before}{var}{after}")))
                }) || stripped.contains(&format!("{{{var}}}"));
                if shown {
                    let line = production[..at].matches('\n').count() + 1;
                    offenders.push(format!("{file}:{line}"));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "these reply parses show serde's text, which quotes the rejected value: {offenders:?}"
        );
    }

    /// Row 4: only the first line survives a multi-line body, and an embedded
    /// API key is redacted (defence-in-depth via ai::sanitize_error_message).
    #[test]
    fn sanitize_api_error_keeps_first_line_and_redacts_secrets() {
        let body = "Auth failed: sk-ant-1234567890abcdefghij rejected\nstack trace line 2";
        let out = sanitize_api_error(body);
        assert!(
            !out.contains("sk-ant-1234567890abcdefghij"),
            "the API key must be redacted"
        );
        assert!(out.contains("[REDACTED]"));
        assert!(!out.contains("stack trace"), "only the first line is kept");
    }

    /// A queue no front end reads keeps the newest warnings and counts the
    /// ones it dropped: it kept the oldest and dropped the newest silently.
    /// CodeRabbit 4575254538: every test that reads or fills the process
    /// warning queue directly holds `WARNING_QUEUE_TEST_LOCK` from its first
    /// statement, in every module of the crate. Read from the sources: a new
    /// test that uses the queue without the lock fails here.
    #[test]
    fn every_test_of_the_process_warning_queue_holds_its_lock() {
        let sources = [
            ("providers/mod.rs", include_str!("mod.rs")),
            ("providers/b2.rs", include_str!("b2.rs")),
            ("providers/filelu.rs", include_str!("filelu.rs")),
            ("providers/ftp.rs", include_str!("ftp.rs")),
            ("providers/s3.rs", include_str!("s3.rs")),
            ("providers/sftp.rs", include_str!("sftp.rs")),
            ("providers/directory.rs", include_str!("directory.rs")),
            ("providers/multi_thread.rs", include_str!("multi_thread.rs")),
            ("providers/filen/mod.rs", include_str!("filen/mod.rs")),
            ("providers/github/mod.rs", include_str!("github/mod.rs")),
            ("mcp/server.rs", include_str!("../mcp/server.rs")),
            (
                "provider_commands.rs",
                include_str!("../provider_commands.rs"),
            ),
            (
                "provider_transfer_executor.rs",
                include_str!("../provider_transfer_executor.rs"),
            ),
            (
                "ai_core/gui_tools.rs",
                include_str!("../ai_core/gui_tools.rs"),
            ),
        ];
        let test_attr = regex::Regex::new(
            r"(?m)^( *)#\[(?:tokio::)?test(?:\([^)]*\))?\]\s*(?:async )?fn (\w+)",
        )
        .unwrap();
        let uses = regex::Regex::new(r"\b(?:take_warnings\(\)|report_warning\()").unwrap();
        let mut locked = 0;
        for (file, source) in sources {
            for test in test_attr.captures_iter(source) {
                // A test's body: up to the brace that closes it, at its own
                // indentation (rustfmt's), so the code after a test module
                // is never read as part of its last test.
                let start = test.get(0).unwrap().end();
                let close = format!("\n{}}}\n", &test[1]);
                let end = source[start..]
                    .find(&close)
                    .map_or(source.len(), |at| start + at);
                let body = &source[start..end];
                if &test[2] == "every_test_of_the_process_warning_queue_holds_its_lock" {
                    continue;
                }
                let Some(first_use) = uses.find(body) else {
                    continue;
                };
                let lock = body.find("WARNING_QUEUE_TEST_LOCK");
                assert!(
                    lock.is_some_and(|at| at < first_use.start()),
                    "{file}: {} uses the process warning queue without holding its lock",
                    &test[2]
                );
                locked += 1;
            }
        }
        // 17 since `provider_commands.rs` added
        // `a_superseded_connect_with_warnings_is_still_refused`.
        assert_eq!(locked, 17, "the tests that use the process warning queue");
    }

    #[test]
    fn the_warning_queue_keeps_the_newest_and_counts_the_dropped() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.blocking_lock();
        for i in 0..MAX_PENDING_WARNINGS + 3 {
            report_warning(format!("w{i}"));
        }
        let taken = take_warnings();
        assert_eq!(taken.len(), MAX_PENDING_WARNINGS + 1, "{taken:?}");
        assert!(
            taken[0].starts_with("3 earlier warnings were dropped"),
            "{taken:?}"
        );
        assert_eq!(taken[1], "w3");
        assert_eq!(
            taken.last().unwrap(),
            &format!("w{}", MAX_PENDING_WARNINGS + 2)
        );
        assert!(take_warnings().is_empty());
    }

    /// The shared look before a rename, on a local folder: a file or a folder
    /// at the destination is AlreadyExists, a free name passes, and the
    /// source found under another letter case (as a case-insensitive backend
    /// reports it) is not another item.
    #[tokio::test]
    async fn the_shared_look_refuses_a_taken_destination_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), b"A").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"B").unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        let mut provider = directory::DirectoryProvider::mtp(
            dir.path().to_path_buf(),
            "dev".to_string(),
            "Device".to_string(),
        );
        provider.connect().await.expect("connect");
        for to in ["/b.txt", "/d", "/d/"] {
            let outcome = refuse_occupied_destination(&mut provider, "/a.txt", to).await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{to}: {outcome:?}"
            );
        }
        refuse_occupied_destination(&mut provider, "/a.txt", "/c.txt")
            .await
            .expect("a free name");
    }

    /// A case-insensitive backend answers `stat("/Readme.TXT")` with the
    /// source it stored as `readme.txt`: that is no other item. The other
    /// spelling stored as such, or a different name, is.
    #[test]
    fn only_the_source_found_under_another_case_is_not_another_item() {
        assert!(is_the_source_under_another_case(
            "/d/readme.txt",
            "/d/Readme.TXT",
            "readme.txt"
        ));
        assert!(!is_the_source_under_another_case(
            "/d/readme.txt",
            "/d/Readme.TXT",
            "Readme.TXT"
        ));
        assert!(!is_the_source_under_another_case(
            "/d/a.txt", "/d/b.txt", "a.txt"
        ));
        assert!(!is_the_source_under_another_case(
            "/d/a.txt",
            "/d/a.txt/",
            "a.txt"
        ));
    }

    #[test]
    fn a_replace_across_types_is_refused_as_already_exists() {
        assert!(refuse_replace_across_types("/x", false, false).is_ok());
        assert!(refuse_replace_across_types("/x", true, true).is_ok());
        for (source_is_dir, occupant_is_dir) in [(false, true), (true, false)] {
            let refused = refuse_replace_across_types("/x", source_is_dir, occupant_is_dir);
            assert!(
                matches!(refused, Err(ProviderError::AlreadyExists(_))),
                "{refused:?}"
            );
        }
    }

    /// Hidden, unique, naming what it stands in for, and never a name that a
    /// server refuses out of the box: Apache's default configuration denies
    /// every name that begins with `.ht` (measured on the lab WebDAV on
    /// 2026-10-10: PUT and MOVE to `.html.txt.aeroftp-replaced-1` answer
    /// 403), so setting `html.txt` aside failed before anything moved.
    #[test]
    fn a_set_aside_name_is_hidden_unique_readable_and_never_refused_by_default() {
        for name in ["report.pdf", "html.txt", "htdocs", "ht", ".htaccess", "a"] {
            let aside = set_aside_name(name);
            assert!(aside.starts_with('.'), "{aside}");
            assert!(aside.contains(name), "{aside}");
            assert!(aside.contains("aeroftp-replaced"), "{aside}");
            assert!(!aside.starts_with(".ht"), "{aside}");
            assert_ne!(aside, set_aside_name(name));
        }
    }

    /// The length asked is a limit in characters, and only shortens a name
    /// past it: a server without one keeps the whole name, as before.
    #[test]
    fn a_set_aside_name_is_cut_only_past_the_length_given() {
        let name = "\u{e9}".repeat(100);
        for (max, kept) in [(usize::MAX, 100), (127, 100), (126, 99), (30, 3)] {
            let aside = set_aside_name_within(&name, max);
            let (_, rest) = aside[1..].split_once('.').expect("the marker");
            assert_eq!(rest.chars().count(), kept, "{max}");
            assert_eq!(is_set_aside_copy_of(&aside, &name), kept == 100, "{max}");
        }
    }

    /// Row 4: an empty body degrades to a stable placeholder, never panics.
    #[test]
    fn sanitize_api_error_empty_body_falls_back() {
        assert_eq!(sanitize_api_error(""), "unknown error");
    }
}

#[cfg(test)]
mod documented_file_limits_tests {
    use super::*;

    /// No official number, no value: these must never produce a warning.
    #[test]
    fn providers_without_a_documented_limit_have_none() {
        for provider in [
            ProviderType::Ftp,
            ProviderType::Sftp,
            ProviderType::WebDav,
            ProviderType::S3,
            ProviderType::Swift,
            ProviderType::Mega,
            ProviderType::Filen,
            ProviderType::Jottacloud,
            ProviderType::PCloud,
            ProviderType::OpenDrive,
            ProviderType::GitLab,
            ProviderType::Immich,
        ] {
            assert_eq!(
                documented_file_limits(provider),
                DocumentedFileLimits::default(),
                "{provider:?}"
            );
        }
    }

    #[test]
    fn a_documented_limit_is_the_highest_plan_and_the_larger_reading() {
        // Zoho WorkDrive: Starter 10 GB, Team 50 GB, Business 250 GB.
        assert_eq!(
            documented_file_limits(ProviderType::ZohoWorkdrive).max_file_size,
            Some(250 * GIB)
        );
        // Dropbox: 2 TB in the help center against 350 GB in the API spec.
        assert_eq!(
            documented_file_limits(ProviderType::Dropbox).max_file_size,
            Some(2_199_019_061_248)
        );
        assert_eq!(
            documented_file_limits(ProviderType::Box).max_name_chars,
            Some(255)
        );
    }

    /// What the provider set itself (S3 on AWS) is never replaced.
    #[test]
    fn provider_values_win_over_the_table() {
        let hints = TransferOptimizationHints {
            max_file_size: Some(7),
            ..Default::default()
        }
        .with_documented_limits(documented_file_limits(ProviderType::Box));
        assert_eq!(hints.max_file_size, Some(7));
        assert_eq!(hints.max_name_chars, Some(255));
    }
}

#[cfg(test)]
mod non_recursive_delete_tests {
    use super::*;

    type Answer<T> = fn() -> Result<T, ProviderError>;

    /// Scripted `stat`, `list`, `delete` and `rmdir`; every call is recorded.
    struct Scripted {
        photos: bool,
        stat: Answer<RemoteEntry>,
        list: Answer<Vec<RemoteEntry>>,
        delete: Answer<()>,
        rmdir: Answer<()>,
        versions: Answer<Vec<FileVersion>>,
        calls: Vec<&'static str>,
    }

    impl Scripted {
        fn new(stat: Answer<RemoteEntry>, list: Answer<Vec<RemoteEntry>>) -> Self {
            Self {
                photos: false,
                stat,
                list,
                delete: || Ok(()),
                rmdir: || Ok(()),
                versions: || Ok(Vec::new()),
                calls: Vec::new(),
            }
        }
    }

    fn file() -> Result<RemoteEntry, ProviderError> {
        Ok(RemoteEntry::file("f".to_string(), "/f".to_string(), 1))
    }

    fn dir() -> Result<RemoteEntry, ProviderError> {
        Ok(RemoteEntry::directory("d".to_string(), "/d".to_string()))
    }

    fn one_child() -> Result<Vec<RemoteEntry>, ProviderError> {
        Ok(vec![RemoteEntry::file(
            ".keep".to_string(),
            "/d/.keep".to_string(),
            0,
        )])
    }

    fn no_child() -> Result<Vec<RemoteEntry>, ProviderError> {
        Ok(Vec::new())
    }

    fn not_found<T>() -> Result<T, ProviderError> {
        Err(ProviderError::NotFound("/d".to_string()))
    }

    #[tokio::test]
    async fn a_photo_copy_must_appear_in_its_album() {
        let mut p = Scripted::new(not_found, no_child);
        p.photos = true;
        assert!(p
            .upload_copy("local", "/album/photo.jpg", None)
            .await
            .is_err());
        assert_eq!(p.calls, ["stat", "upload", "stat"]);

        p.calls.clear();
        let outside = p.upload_copy("local", "/photo.jpg", None).await;
        assert!(matches!(outside, Err(ProviderError::NotSupported(_))));
        assert!(p.calls.is_empty(), "{:?}", p.calls);
    }

    #[async_trait]
    impl StorageProvider for Scripted {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            if self.photos {
                ProviderType::GooglePhotos
            } else {
                ProviderType::S3
            }
        }
        fn display_name(&self) -> String {
            "scripted".to_string()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, _path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            self.calls.push("list");
            (self.list)()
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".to_string())
        }
        async fn cd(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote_path: &str,
            _local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("download".to_string()))
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::NotSupported("download_to_bytes".to_string()))
        }
        async fn upload(
            &mut self,
            _local_path: &str,
            _remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            if self.photos {
                self.calls.push("upload");
                return Ok(());
            }
            Err(ProviderError::NotSupported("upload".to_string()))
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("mkdir".to_string()))
        }
        async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
            self.calls.push("delete");
            (self.delete)()
        }
        async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.calls.push("rmdir");
            // The contract every backend keeps now: a directory that lists
            // anything is refused, and only an empty one reaches the delete.
            let children = (self.list)()?;
            if !children.is_empty() {
                return Err(directory_not_empty(path, children.len()));
            }
            (self.rmdir)()
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            self.calls.push("rmdir_recursive");
            Ok(())
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".to_string()))
        }
        async fn stat(&mut self, _path: &str) -> Result<RemoteEntry, ProviderError> {
            self.calls.push("stat");
            (self.stat)()
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            Err(ProviderError::NotFound(path.to_string()))
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("scripted".to_string())
        }
        async fn list_versions(&mut self, _path: &str) -> Result<Vec<FileVersion>, ProviderError> {
            self.calls.push("list_versions");
            (self.versions)()
        }
        async fn delete_version(
            &mut self,
            _path: &str,
            _version_id: &str,
        ) -> Result<(), ProviderError> {
            self.calls.push("delete_version");
            Ok(())
        }
    }

    fn version(id: &str, deleted: bool) -> FileVersion {
        FileVersion {
            id: id.to_string(),
            modified: None,
            size: 1,
            modified_by: None,
            deleted,
        }
    }

    #[tokio::test]
    async fn a_purge_of_the_live_version_on_top_is_refused_and_older_rows_or_a_marker_are_not() {
        let mut live = Scripted::new(file, no_child);
        live.versions = || Ok(vec![version("v3", false), version("v2", false)]);
        let refused = refuse_a_purge_of_the_live_version(&mut live, "/f", "v3").await;
        assert!(
            matches!(&refused, Err(ProviderError::NotSupported(m)) if m.contains("nothing was purged")),
            "{refused:?}"
        );
        refuse_a_purge_of_the_live_version(&mut live, "/f", "v2")
            .await
            .unwrap();
        assert_eq!(live.calls, ["list_versions", "list_versions"]);

        let mut marker = Scripted::new(file, no_child);
        marker.versions = || Ok(vec![version("m4", true), version("v3", false)]);
        refuse_a_purge_of_the_live_version(&mut marker, "/f", "m4")
            .await
            .unwrap();

        let mut bound = Scripted::new(file, no_child);
        bound.versions = || Ok(vec![version("7:3", false), version("7:2", false)]);
        assert!(refuse_a_purge_of_the_live_version(&mut bound, "/f", "3")
            .await
            .is_err());

        // A listing denied cannot tell the live version: no purge.
        let mut denied = Scripted::new(file, no_child);
        denied.versions = || Err(ProviderError::PermissionDenied("listing".into()));
        let unknown = refuse_a_purge_of_the_live_version(&mut denied, "/f", "v3").await;
        assert!(
            matches!(&unknown, Err(ProviderError::PermissionDenied(m)) if m.contains("cannot tell the live version")),
            "{unknown:?}"
        );
        assert_eq!(denied.calls, ["list_versions"]);

        let mut cut = Scripted::new(file, no_child);
        cut.versions = || Err(ProviderError::ConnectionLost("reset".into()));
        let failed = refuse_a_purge_of_the_live_version(&mut cut, "/f", "v2").await;
        assert!(
            matches!(&failed, Err(ProviderError::TransferFailed(m)) if m.contains("nothing was purged")),
            "{failed:?}"
        );
        let mut gone = Scripted::new(file, no_child);
        gone.versions = not_found;
        assert!(matches!(
            refuse_a_purge_of_the_live_version(&mut gone, "/f", "v2").await,
            Err(ProviderError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn recursive_remove_selects_the_file_verb_and_keeps_failures_closed() {
        let mut regular = Scripted::new(file, no_child);
        delete_recursive(&mut regular, "/f").await.unwrap();
        assert_eq!(regular.calls, ["stat", "delete"]);

        let mut directory = Scripted::new(dir, one_child);
        delete_recursive(&mut directory, "/d").await.unwrap();
        assert_eq!(directory.calls, ["stat", "rmdir_recursive"]);

        let mut link = Scripted::new(
            || {
                let mut entry = dir()?;
                entry.is_symlink = true;
                Ok(entry)
            },
            one_child,
        );
        delete_recursive(&mut link, "/l").await.unwrap();
        assert_eq!(link.calls, ["stat", "delete"]);

        let mut denied = Scripted::new(
            || Err(ProviderError::PermissionDenied("denied".into())),
            no_child,
        );
        assert!(matches!(
            delete_recursive(&mut denied, "/d").await,
            Err(ProviderError::PermissionDenied(_))
        ));
        assert_eq!(denied.calls, ["stat"]);

        let mut prefix = Scripted::new(not_found, one_child);
        delete_recursive(&mut prefix, "/d").await.unwrap();
        assert_eq!(prefix.calls, ["stat", "list", "rmdir_recursive"]);

        let mut stray = Scripted::new(not_found, || {
            Ok(vec![RemoteEntry::file("other".into(), "/other".into(), 1)])
        });
        assert!(delete_recursive(&mut stray, "/d").await.is_err());
        assert_eq!(stray.calls, ["stat", "list"]);

        for root in ["/", "", ".", "/a/..", "/a/../"] {
            let mut provider = Scripted::new(dir, one_child);
            assert!(
                delete_recursive(&mut provider, root).await.is_err(),
                "{root:?}"
            );
            assert!(
                provider.calls.is_empty(),
                "no mutation or listing of {root:?}"
            );
        }
    }

    #[tokio::test]
    async fn cross_profile_skip_uses_the_one_way_window_and_size_only_fallback() {
        use crate::cross_profile_transfer::{should_skip_existing, CrossProfileTransferEntry};
        let mut dest = Scripted::new(
            || {
                let mut entry = file()?;
                entry.modified = Some("2026-10-19T10:00:10Z".into());
                Ok(entry)
            },
            no_child,
        );
        for (modified, size, precision, expected) in [
            (
                Some("2026-10-19T12:00:10+02:00"),
                1,
                Some(std::time::Duration::from_secs(1)),
                true,
            ),
            (
                Some("2026-10-19T10:00:12Z"),
                1,
                Some(std::time::Duration::from_secs(1)),
                true,
            ),
            (
                Some("2026-10-19T10:00:13Z"),
                1,
                Some(std::time::Duration::from_secs(1)),
                false,
            ),
            (
                Some("2020-01-01T00:00:00Z"),
                1,
                Some(std::time::Duration::from_secs(1)),
                true,
            ),
            (Some("2030-01-01T00:00:00Z"), 1, None, true),
            (None, 1, Some(std::time::Duration::from_secs(1)), true),
            (
                Some("not a date"),
                1,
                Some(std::time::Duration::from_secs(1)),
                true,
            ),
            (None, 2, None, false),
        ] {
            let source = CrossProfileTransferEntry {
                source_path: "/src".into(),
                dest_path: "/f".into(),
                display_name: "f".into(),
                size,
                modified: modified.map(str::to_owned),
                is_dir: false,
            };
            assert_eq!(
                should_skip_existing(precision, &mut dest, "/f", &source)
                    .await
                    .unwrap(),
                expected,
                "{source:?}"
            );
        }
        let source = CrossProfileTransferEntry {
            source_path: "/src".into(),
            dest_path: "/d".into(),
            display_name: "d".into(),
            size: 0,
            modified: None,
            is_dir: false,
        };
        assert!(
            !should_skip_existing(None, &mut Scripted::new(dir, no_child), "/d", &source)
                .await
                .unwrap()
        );
        assert!(!should_skip_existing(
            None,
            &mut Scripted::new(not_found, no_child),
            "/d",
            &source
        )
        .await
        .unwrap());
        let mut denied = Scripted::new(
            || Err(ProviderError::PermissionDenied("denied".into())),
            no_child,
        );
        assert!(matches!(
            should_skip_existing(None, &mut denied, "/d", &source).await,
            Err(ProviderError::PermissionDenied(_))
        ));
    }

    /// `rm` without `-r` of a folder that still held files deleted them on
    /// every backend whose delete or rmdir of a folder takes its content
    /// along (S3, Azure, Drive, OneDrive, Dropbox, pCloud, Box, MEGA, ...).
    #[tokio::test]
    async fn a_directory_with_content_is_refused() {
        let mut p = Scripted::new(dir, one_child);
        let result = delete_non_recursive(&mut p, "/d").await;
        assert!(
            matches!(result, Err(ProviderError::DirectoryNotEmpty(ref m)) if m.contains("1 entry")),
            "{result:?}"
        );
        assert_eq!(p.calls, ["stat", "rmdir"]);
    }

    #[tokio::test]
    async fn an_empty_directory_is_removed_with_rmdir() {
        let mut p = Scripted::new(dir, no_child);
        delete_non_recursive(&mut p, "/d").await.expect("rm");
        assert_eq!(p.calls, ["stat", "rmdir"]);
    }

    #[tokio::test]
    async fn a_file_and_a_link_to_a_directory_go_through_delete() {
        let mut f = Scripted::new(file, one_child);
        delete_non_recursive(&mut f, "/f").await.expect("rm");
        assert_eq!(f.calls, ["stat", "delete"]);

        let link = || {
            let mut entry = RemoteEntry::directory("l".to_string(), "/l".to_string());
            entry.is_symlink = true;
            Ok(entry)
        };
        let mut l = Scripted::new(link, one_child);
        delete_non_recursive(&mut l, "/l").await.expect("rm");
        assert_eq!(l.calls, ["stat", "delete"]);
    }

    /// An object store sees no directory behind `d` (NotFound), Box and
    /// GitHub fail to parse a folder (ParseError): the listing decides.
    #[tokio::test]
    async fn a_directory_stat_cannot_describe_is_judged_by_its_listing() {
        let mut full = Scripted::new(not_found, one_child);
        let result = delete_non_recursive(&mut full, "/d").await;
        assert!(
            matches!(result, Err(ProviderError::DirectoryNotEmpty(_))),
            "{result:?}"
        );
        assert_eq!(full.calls, ["stat", "list"]);

        let mut parse = Scripted::new(
            || Err(ProviderError::ParseError("an array".to_string())),
            one_child,
        );
        let result = delete_non_recursive(&mut parse, "/d").await;
        assert!(
            matches!(result, Err(ProviderError::DirectoryNotEmpty(_))),
            "{result:?}"
        );

        // The directory marker of an empty S3 folder goes with rmdir; a
        // delete of `d` would answer 204 and leave `d/` in place.
        let mut empty = Scripted::new(not_found, no_child);
        delete_non_recursive(&mut empty, "/d").await.expect("rm");
        assert_eq!(empty.calls, ["stat", "list", "rmdir"]);

        let mut unseen_file = Scripted::new(not_found, no_child);
        unseen_file.rmdir = || Err(ProviderError::ServerError("not a folder".to_string()));
        delete_non_recursive(&mut unseen_file, "/f")
            .await
            .expect("rm");
        assert_eq!(unseen_file.calls, ["stat", "list", "rmdir", "delete"]);

        let mut missing = Scripted::new(not_found, not_found);
        missing.delete = not_found;
        let result = delete_non_recursive(&mut missing, "/x").await;
        assert!(
            matches!(result, Err(ProviderError::NotFound(_))),
            "{result:?}"
        );
        assert_eq!(missing.calls, ["stat", "list", "delete"]);
    }

    /// A listing that failed says nothing about the path. A timeout, a 503
    /// or a lost connection sent a path nobody had looked at to `delete`,
    /// which takes a folder's content along on several backends: the very
    /// thing a non-recursive delete refuses. Only a listing that says there
    /// is no folder there (NotFound) lets the delete go.
    #[tokio::test]
    async fn a_listing_that_failed_removes_nothing() {
        for list in [
            (|| Err(ProviderError::Timeout)) as Answer<Vec<RemoteEntry>>,
            || Err(ProviderError::ServerError("503".to_string())),
            || Err(ProviderError::ConnectionLost("reset".to_string())),
            || Err(ProviderError::NetworkError("reset".to_string())),
            || Err(ProviderError::PermissionDenied("/d".to_string())),
            || Err(ProviderError::ParseError("an html page".to_string())),
        ] {
            let mut p = Scripted::new(not_found, list);
            let result = delete_non_recursive(&mut p, "/d").await;
            assert!(result.is_err(), "{result:?}");
            assert_eq!(p.calls, ["stat", "list"], "{result:?}");
        }
    }

    /// The served DELE and REMOVE delete files only: a directory, empty or
    /// not, is refused with nothing removed, and so is a path whose listing
    /// failed for a reason that says nothing about it.
    #[tokio::test]
    async fn a_file_only_delete_refuses_every_directory() {
        let mut empty = Scripted::new(dir, no_child);
        let result = delete_file_only(&mut empty, "/d").await;
        assert!(
            matches!(result, Err(ProviderError::InvalidPath(ref m)) if m.contains("is a directory")),
            "{result:?}"
        );
        assert_eq!(empty.calls, ["stat"]);

        let mut f = Scripted::new(file, one_child);
        delete_file_only(&mut f, "/f")
            .await
            .expect("DELE of a file");
        assert_eq!(f.calls, ["stat", "delete"]);

        let mut listed = Scripted::new(not_found, one_child);
        assert!(delete_file_only(&mut listed, "/d").await.is_err());
        assert_eq!(listed.calls, ["stat", "list"]);

        let mut unparsed_folder = Scripted::new(
            || Err(ProviderError::ParseError("an array".to_string())),
            no_child,
        );
        assert!(delete_file_only(&mut unparsed_folder, "/d").await.is_err());
        assert_eq!(unparsed_folder.calls, ["stat", "list"]);

        let mut unlisted = Scripted::new(not_found, || Err(ProviderError::Timeout));
        assert!(delete_file_only(&mut unlisted, "/d").await.is_err());
        assert_eq!(unlisted.calls, ["stat", "list"]);

        let mut object_name = Scripted::new(not_found, no_child);
        delete_file_only(&mut object_name, "/f")
            .await
            .expect("DELE");
        assert_eq!(object_name.calls, ["stat", "list", "delete"]);
    }

    /// An ambiguous path (Cloudinary) and a failed `stat` remove nothing.
    #[tokio::test]
    async fn a_stat_that_failed_removes_nothing() {
        for stat in [
            (|| Err(ProviderError::InvalidPath("two items".to_string()))) as Answer<RemoteEntry>,
            || Err(ProviderError::ServerError("503".to_string())),
            || Err(ProviderError::NetworkError("reset".to_string())),
            || Err(ProviderError::Timeout),
            || Err(ProviderError::Cancelled),
        ] {
            let mut p = Scripted::new(stat, no_child);
            assert!(delete_non_recursive(&mut p, "/d").await.is_err());
            assert_eq!(p.calls, ["stat"]);
        }
    }

    /// RMD, SFTP RMDIR, the mount's rmdir and the GUI's non-recursive
    /// folder delete: one call, the backend's own `rmdir`, which refuses a
    /// directory that holds anything (round 2 of the 4.2.1 review).
    #[tokio::test]
    async fn remove_empty_directory_is_the_backends_rmdir() {
        let mut full = Scripted::new(dir, one_child);
        let result = remove_empty_directory(&mut full, "/d").await;
        assert!(
            matches!(result, Err(ProviderError::DirectoryNotEmpty(_))),
            "{result:?}"
        );
        assert_eq!(full.calls, ["rmdir"]);

        let mut empty = Scripted::new(dir, no_child);
        remove_empty_directory(&mut empty, "/d")
            .await
            .expect("rmdir");
        assert_eq!(empty.calls, ["rmdir"]);

        let mut unreadable = Scripted::new(dir, || Err(ProviderError::Timeout));
        assert!(remove_empty_directory(&mut unreadable, "/d").await.is_err());
        assert_eq!(unreadable.calls, ["rmdir"]);
    }

    /// The shared check a backend whose delete takes a directory's content
    /// along runs inside its `rmdir`: dotfiles count, a failed listing
    /// removes nothing.
    #[tokio::test]
    async fn refuse_non_empty_dir_counts_every_entry() {
        let mut full = Scripted::new(dir, || {
            Ok(vec![RemoteEntry::file(
                ".env".to_string(),
                "/d/.env".to_string(),
                1,
            )])
        });
        let result = full.refuse_non_empty_dir("/d").await;
        assert!(
            matches!(result, Err(ProviderError::DirectoryNotEmpty(ref m)) if m.contains("1 entry")),
            "{result:?}"
        );
        let mut empty = Scripted::new(dir, no_child);
        empty.refuse_non_empty_dir("/d").await.expect("empty");
        let mut unreadable = Scripted::new(dir, || Err(ProviderError::Timeout));
        assert!(matches!(
            unreadable.refuse_non_empty_dir("/d").await,
            Err(ProviderError::Timeout)
        ));
    }
}

/// The edit preflight and its refusal texts, and the fake the GUI edit's
/// tests share (`ai_core::gui_tools`).
#[cfg(test)]
pub(crate) mod edit_replace_tests {
    use super::*;
    use std::collections::HashMap;

    /// A backend that answers the two replace questions as told and whose
    /// `replace` behaves accordingly: atomic or set-aside, it puts the file
    /// in place; otherwise it is the rename, which refuses a taken name.
    /// Every upload, replace and delete is recorded.
    ///
    /// `stat` finds nothing unless `modes` or `links` name the path, so the
    /// tests that do not stand on either see the answer of a backend that
    /// cannot describe a file.
    pub(crate) struct EditFake {
        pub(crate) files: HashMap<String, Vec<u8>>,
        pub(crate) uploads: Vec<String>,
        pub(crate) replaces: Vec<(String, String)>,
        pub(crate) deleted: Vec<String>,
        pub(crate) atomic: bool,
        pub(crate) sets_aside: bool,
        /// Unix mode per path, reported by `stat` as `-rw-r--r--`, the way
        /// SFTP reports it. A new path gets 0644, the server default, and a
        /// replace moves the mode of the file it moves, as posix-rename does.
        pub(crate) modes: HashMap<String, u32>,
        /// Symbolic links: path to the target `stat` reports.
        pub(crate) links: HashMap<String, String>,
        /// What `supports_chmod` answers.
        pub(crate) chmod: bool,
        /// When set, `chmod` fails with this.
        pub(crate) chmod_fails_with: Option<String>,
        /// Another client's write, taken by the next upload: the path and
        /// its bytes land on the server right after the upload, between a
        /// caller's preflight and its publish.
        pub(crate) appears_on_upload: Option<(String, Vec<u8>)>,
        /// When set, `list` answers the files directly under the folder
        /// (otherwise an empty folder, which the edit tests rely on).
        pub(crate) lists_files: bool,
        /// Paths whose `delete` fails with PermissionDenied.
        pub(crate) undeletable: Vec<String>,
    }

    impl EditFake {
        /// `/t.txt` holds `old`.
        pub(crate) fn new(atomic: bool, sets_aside: bool) -> Self {
            Self {
                files: HashMap::from([("/t.txt".to_string(), b"old".to_vec())]),
                uploads: Vec::new(),
                replaces: Vec::new(),
                deleted: Vec::new(),
                atomic,
                sets_aside,
                modes: HashMap::new(),
                links: HashMap::new(),
                chmod: false,
                chmod_fails_with: None,
                appears_on_upload: None,
                lists_files: false,
                undeletable: Vec::new(),
            }
        }
    }

    #[async_trait]
    impl StorageProvider for EditFake {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "edit-fake".to_string()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            if !self.lists_files {
                return Ok(Vec::new());
            }
            let dir = path.trim_end_matches('/');
            Ok(self
                .files
                .iter()
                .filter_map(|(p, data)| {
                    let (parent, name) = p.rsplit_once('/')?;
                    (parent == dir)
                        .then(|| RemoteEntry::file(name.to_string(), p.clone(), data.len() as u64))
                })
                .collect())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".to_string())
        }
        async fn cd(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote_path: &str,
            _local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("download".to_string()))
        }
        async fn download_to_bytes(&mut self, path: &str) -> Result<Vec<u8>, ProviderError> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
        }
        async fn upload(
            &mut self,
            local_path: &str,
            remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let data = std::fs::read(local_path).map_err(ProviderError::IoError)?;
            self.uploads.push(remote_path.to_string());
            self.modes.entry(remote_path.to_string()).or_insert(0o644);
            self.files.insert(remote_path.to_string(), data);
            if let Some((path, theirs)) = self.appears_on_upload.take() {
                self.modes.insert(path.clone(), 0o644);
                self.files.insert(path, theirs);
            }
            Ok(())
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
            if self.undeletable.iter().any(|p| p == path) {
                return Err(ProviderError::PermissionDenied(format!("delete {path}")));
            }
            self.deleted.push(path.to_string());
            self.files.remove(path);
            Ok(())
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            if self.files.contains_key(to) {
                return Err(ProviderError::AlreadyExists(to.to_string()));
            }
            let data = self
                .files
                .remove(from)
                .ok_or_else(|| ProviderError::NotFound(from.to_string()))?;
            self.files.insert(to.to_string(), data);
            Ok(())
        }
        async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            if !self.atomic && !self.sets_aside {
                return self.rename(from, to).await;
            }
            let data = self
                .files
                .remove(from)
                .ok_or_else(|| ProviderError::NotFound(from.to_string()))?;
            self.files.insert(to.to_string(), data);
            if let Some(mode) = self.modes.remove(from) {
                self.modes.insert(to.to_string(), mode);
            }
            self.links.remove(to);
            self.replaces.push((from.to_string(), to.to_string()));
            Ok(())
        }
        async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
            Ok(self.atomic)
        }
        fn replace_sets_aside(&self) -> bool {
            self.sets_aside
        }
        fn supports_chmod(&self) -> bool {
            self.chmod
        }
        async fn chmod(&mut self, path: &str, mode: u32) -> Result<(), ProviderError> {
            if let Some(message) = &self.chmod_fails_with {
                return Err(ProviderError::ServerError(message.clone()));
            }
            self.modes.insert(path.to_string(), mode);
            Ok(())
        }
        async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
            let link = self.links.get(path).cloned();
            let mode = self.modes.get(path).copied();
            if link.is_none() && mode.is_none() {
                return Err(ProviderError::NotFound(path.to_string()));
            }
            let size = self.files.get(path).map_or(0, |data| data.len() as u64);
            let mut entry = RemoteEntry::file(path.to_string(), path.to_string(), size);
            entry.is_symlink = link.is_some();
            entry.link_target = link;
            entry.permissions = mode.map(|mode| {
                let bit = |mask: u32, letter: char| if mode & mask != 0 { letter } else { '-' };
                [
                    '-',
                    bit(0o400, 'r'),
                    bit(0o200, 'w'),
                    bit(0o100, 'x'),
                    bit(0o040, 'r'),
                    bit(0o020, 'w'),
                    bit(0o010, 'x'),
                    bit(0o004, 'r'),
                    bit(0o002, 'w'),
                    bit(0o001, 'x'),
                ]
                .iter()
                .collect()
            });
            Ok(entry)
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            Err(ProviderError::NotFound(path.to_string()))
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            Ok(self.files.contains_key(path))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("edit-fake".to_string())
        }
    }

    /// The four answers of the edit preflight: atomic passes either way; a
    /// set-aside backend passes only with the opt-in and is offered it
    /// without; a backend with neither refuses both, and never offers it.
    #[tokio::test]
    async fn the_edit_preflight_offers_the_opt_in_only_where_it_works() {
        for (atomic, sets_aside, allow, passes, names_opt_in) in [
            (true, false, false, true, false),
            (true, false, true, true, false),
            (false, true, false, false, true),
            (false, true, true, true, false),
            (false, false, false, false, false),
            (false, false, true, false, true),
        ] {
            let mut p = EditFake::new(atomic, sets_aside);
            let outcome = ensure_edit_can_replace(&mut p, "/t.txt", allow, "`--opt`").await;
            let case = format!("atomic {atomic}, sets aside {sets_aside}, opt-in {allow}");
            assert_eq!(outcome.is_ok(), passes, "{case}: {outcome:?}");
            if let Ok(publish) = outcome {
                assert_eq!(publish, StagedPublish::Replace, "{case}: the file is there");
                continue;
            }
            if let Err(e) = outcome {
                let text = e.to_string();
                assert!(text.contains("Nothing was written"), "{case}: {text}");
                assert_eq!(text.contains("`--opt`"), names_opt_in, "{case}: {text}");
            }
            assert!(p.uploads.is_empty() && p.replaces.is_empty(), "{case}");
        }
    }

    /// CodeRabbit on #1180: the opt-in replaces through a set-aside only a
    /// file the check found at the target. Onto a free name the publish is
    /// the creation, which refuses what another client writes there after
    /// the check instead of setting it aside and deleting it.
    #[tokio::test]
    async fn an_opt_in_onto_a_free_name_stays_a_creation() {
        let mut p = EditFake::new(false, true);
        p.files.clear();
        let edit = ensure_edit_can_replace(&mut p, "/t.txt", true, "`--opt`").await;
        assert_eq!(edit.ok(), Some(StagedPublish::Create));
        let marker = ensure_marker_replace(&mut p, "/.aerocrypt.tsv", true, None).await;
        assert_eq!(marker.ok(), Some(StagedPublish::Create));
        p.files.insert("/t.txt".to_string(), b"theirs".to_vec());
        p.files
            .insert("/.aerocrypt.tsv".to_string(), b"theirs".to_vec());
        let edit = ensure_edit_can_replace(&mut p, "/t.txt", true, "`--opt`").await;
        assert_eq!(edit.ok(), Some(StagedPublish::Replace));
        let marker = ensure_marker_replace(&mut p, "/.aerocrypt.tsv", true, None).await;
        assert_eq!(marker.ok(), Some(StagedPublish::Replace));
        assert!(p.uploads.is_empty() && p.replaces.is_empty());
    }

    #[test]
    fn permission_mode_reads_the_forms_providers_report() {
        for (text, mode) in [
            ("rw-------", Some(0o600)),
            ("-rw-------", Some(0o600)),
            ("-rwxr-xr-x", Some(0o755)),
            ("-rw-r--r--+", Some(0o644)),
            ("-rwsr-xr-x", Some(0o4755)),
            ("-rwxr-sr-T", Some(0o3754)),
            ("drwxrwxrwt", Some(0o1777)),
            ("0644", Some(0o644)),
            ("644", Some(0o644)),
            ("100600", Some(0o600)),
            ("adfrw", None),
            ("public", None),
            ("-rw-r--r", None),
            ("-rw-r--r-q", None),
            ("", None),
        ] {
            assert_eq!(permission_mode(text), mode, "{text:?}");
        }
    }

    /// A link's target is named so the caller can edit it instead: as it
    /// is when absolute, resolved against the link's folder when relative.
    #[test]
    fn an_edit_of_a_link_names_the_file_it_points_to() {
        let mut entry = RemoteEntry::file(".env".into(), "/srv/app/.env".into(), 0);
        assert!(refuse_edit_of_symlink(&entry, "/srv/app/.env").is_ok());
        entry.is_symlink = true;
        entry.link_target = Some("../shared/.env".into());
        let text = refuse_edit_of_symlink(&entry, "/srv/app/.env").unwrap_err();
        assert!(text.contains("`/srv/app/../shared/.env`"), "{text}");
        assert!(text.contains("Nothing was written"), "{text}");
        entry.link_target = Some("/etc/app.env".into());
        let text = refuse_edit_of_symlink(&entry, "/srv/app/.env").unwrap_err();
        assert!(text.contains("`/etc/app.env`"), "{text}");
        entry.link_target = None;
        let text = refuse_edit_of_symlink(&entry, "/srv/app/.env").unwrap_err();
        assert!(text.contains("symbolic link"), "{text}");
    }

    /// Only a provider with `chmod` has a mode to carry over, and a
    /// permission string that is not a mode is reported, not guessed.
    #[test]
    fn an_edit_carries_the_mode_only_where_chmod_can_set_it() {
        let mut entry = RemoteEntry::file("f".into(), "/f".into(), 0);
        assert_eq!(EditOriginal::of(&entry, true), EditOriginal::Nothing);
        entry.permissions = Some("-rw-------".into());
        assert_eq!(EditOriginal::of(&entry, false), EditOriginal::Nothing);
        assert_eq!(EditOriginal::of(&entry, true), EditOriginal::Mode(0o600));
        entry.permissions = Some("adfrw".into());
        assert_eq!(
            EditOriginal::of(&entry, true),
            EditOriginal::Unreadable("adfrw".into())
        );
    }

    /// A refused marker publish names no way around it. The generic refusal
    /// offers `put` over the file, and before that the edit flags: a marker
    /// has neither, since the new one exists only inside the operation that
    /// built it and a marker cut short by a rewrite in place cannot open the
    /// vault. It says that nothing was written, and which marker.
    #[tokio::test]
    async fn a_marker_refusal_offers_no_put_and_no_edit_opt_in() {
        for sets_aside in [false, true] {
            let mut p = EditFake::new(false, sets_aside);
            p.files
                .insert("/.aerocrypt.tsv".to_string(), b"marker".to_vec());
            let text = ensure_marker_replace(&mut p, "/.aerocrypt.tsv", false, None)
                .await
                .unwrap_err()
                .to_string();
            assert!(text.contains("Nothing was written"), "{text}");
            assert!(text.contains("`/.aerocrypt.tsv`"), "{text}");
            assert!(
                !text.contains("`put`"),
                "a marker refusal must not send the user to upload over it: {text}"
            );
            assert!(
                !text.contains("allow-non-atomic") && !text.contains("allow_non_atomic"),
                "a marker refusal must not suggest an edit flag: {text}"
            );
            assert!(p.uploads.is_empty() && p.replaces.is_empty());
            assert_eq!(
                p.files.get("/.aerocrypt.tsv").map(Vec::as_slice),
                Some(&b"marker"[..])
            );
        }
    }

    /// Policy C (owner, 2026-10-11): a marker that already exists is
    /// replaced through a set-aside only with the user's consent. Every
    /// combination of backend, target and consent, before anything is
    /// staged: with consent a set-aside backend replaces the marker that is
    /// there and still only creates onto a free name, and a backend with
    /// neither is refused; without it the check is the file one, and a refusal
    /// on a set-aside backend names the caller's opt-in, nowhere else.
    #[tokio::test]
    async fn a_marker_is_replaced_through_a_set_aside_only_with_consent() {
        const OPT_IN: &str = "`--allow-non-atomic`";
        for atomic in [false, true] {
            for sets_aside in [false, true] {
                for occupied in [false, true] {
                    for consent in [false, true] {
                        let mut p = EditFake::new(atomic, sets_aside);
                        if occupied {
                            p.files
                                .insert("/.aerocrypt.tsv".to_string(), b"marker".to_vec());
                        }
                        let outcome =
                            ensure_marker_replace(&mut p, "/.aerocrypt.tsv", consent, Some(OPT_IN))
                                .await;
                        let case = format!(
                            "atomic {atomic}, sets aside {sets_aside}, occupied {occupied}, \
                             consent {consent}: {outcome:?}"
                        );
                        // Consent widens a set-aside backend to the marker
                        // that is there, never to a name found free.
                        let expected = if atomic {
                            Some(StagedPublish::Replace)
                        } else if sets_aside && !occupied {
                            Some(StagedPublish::Create)
                        } else if sets_aside && consent {
                            Some(StagedPublish::Replace)
                        } else {
                            None
                        };
                        match (&outcome, expected) {
                            (Ok(publish), Some(want)) => assert_eq!(*publish, want, "{case}"),
                            (Err(ProviderError::NotSupported(text)), None) => {
                                assert!(text.contains("Nothing was written"), "{case}");
                                assert_eq!(
                                    text.contains(OPT_IN),
                                    sets_aside && !consent,
                                    "the opt-in is named only where it would work: {case}"
                                );
                            }
                            _ => panic!("{case}"),
                        }
                        assert!(p.uploads.is_empty() && p.replaces.is_empty(), "{case}");
                    }
                }
            }
        }
        let mut no_opt_in = EditFake::new(false, true);
        no_opt_in
            .files
            .insert("/.aerocrypt.tsv".to_string(), b"marker".to_vec());
        let text = ensure_marker_replace(&mut no_opt_in, "/.aerocrypt.tsv", false, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(!text.contains("allow-non-atomic"), "{text}");
    }

    #[test]
    fn a_set_aside_copy_is_recognised_by_its_exact_shape() {
        let name = ".aerocrypt.tsv";
        let made = set_aside_name(name);
        assert!(is_set_aside_copy_of(&made, name), "{made}");
        assert!(is_set_aside_copy_of(
            ".aeroftp-replaced-0a1b2c3d..aerocrypt.tsv",
            name
        ));
        for other in [
            ".aerocrypt.tsv",
            ".aeroftp-replaced-0a1b2c3d.aerocrypt.tsv",
            ".aeroftp-replaced-0A1B2C3D..aerocrypt.tsv",
            ".aeroftp-replaced-0a1b2c3..aerocrypt.tsv",
            ".aeroftp-replaced-0a1b2c3d..aerocrypt.tsv.bak",
            ".aeroftp-replaced-0a1b2c3d..aeroftp-crypt.json",
        ] {
            assert!(!is_set_aside_copy_of(other, name), "{other}");
        }
    }

    /// After a revocation a set-aside copy of the marker still opens with
    /// the revoked factor: every copy in the folder goes, this run's and
    /// older ones, and one that cannot be deleted is answered by its path.
    #[tokio::test]
    async fn set_aside_copies_are_deleted_and_the_undeletable_named() {
        let mut p = EditFake::new(false, true);
        p.lists_files = true;
        for path in [
            "/v/.aerocrypt.tsv",
            "/v/.aeroftp-replaced-00000001..aerocrypt.tsv",
            "/v/.aeroftp-replaced-00000002..aerocrypt.tsv",
            "/v/.aeroftp-replaced-00000003.other.txt",
            "/w/.aeroftp-replaced-00000004..aerocrypt.tsv",
        ] {
            p.files.insert(path.to_string(), b"x".to_vec());
        }
        p.undeletable
            .push("/v/.aeroftp-replaced-00000002..aerocrypt.tsv".to_string());
        let left = remove_set_aside_copies(&mut p, "/v", ".aerocrypt.tsv").await;
        assert_eq!(p.deleted, ["/v/.aeroftp-replaced-00000001..aerocrypt.tsv"]);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].0, "/v/.aeroftp-replaced-00000002..aerocrypt.tsv");
        assert!(matches!(left[0].1, ProviderError::PermissionDenied(_)));
    }

    #[tokio::test]
    async fn the_marker_replace_mode_matches_what_the_publish_check_allows() {
        for (atomic, sets_aside, mode) in [
            (true, false, MarkerReplaceMode::Atomic),
            (true, true, MarkerReplaceMode::Atomic),
            (false, true, MarkerReplaceMode::SetsAside),
            (false, false, MarkerReplaceMode::Unsupported),
        ] {
            let mut p = EditFake::new(atomic, sets_aside);
            assert_eq!(marker_replace_mode(&mut p).await.unwrap(), mode);
        }
    }

    /// A marker written where none is (the heal of a missing one, a legacy
    /// migration) replaces nothing. On a backend whose replace sets the old
    /// item aside, the publish onto a free name is its rename, one step with
    /// no moment in which a file is missing, so the preflight passes and
    /// answers a creation; a backend whose replace is only its rename may
    /// have no rename at all, and is still refused.
    #[tokio::test]
    async fn a_publish_onto_a_free_name_passes_where_the_replace_sets_aside() {
        for (sets_aside, passes) in [(true, true), (false, false)] {
            let mut p = EditFake::new(false, sets_aside);
            let marker = ensure_marker_replace(&mut p, "/.aerocrypt.tsv", false, None).await;
            let file = ensure_atomic_replace(&mut p, "/.aerocrypt.tsv").await;
            for outcome in [&marker, &file] {
                assert_eq!(
                    outcome.as_ref().ok(),
                    passes.then_some(&StagedPublish::Create),
                    "sets aside {sets_aside}: {outcome:?}"
                );
            }
            assert!(p.uploads.is_empty() && p.replaces.is_empty());
        }
        let mut atomic = EditFake::new(true, false);
        let publish = ensure_marker_replace(&mut atomic, "/.aerocrypt.tsv", false, None).await;
        assert_eq!(publish.ok(), Some(StagedPublish::Replace));
        let publish = ensure_atomic_replace(&mut atomic, "/.aerocrypt.tsv").await;
        assert_eq!(publish.ok(), Some(StagedPublish::Replace));
    }

    /// CodeRabbit on #1154: a creation leaves alone an item another client
    /// put at the target after the check, answers AlreadyExists, and never
    /// replaces; onto a name still free it moves the staged file in.
    #[tokio::test]
    async fn a_creation_never_replaces_what_another_client_wrote() {
        let mut p = EditFake::new(false, true);
        p.files = HashMap::from([
            ("/m.tmp".to_string(), b"ours".to_vec()),
            ("/m.tsv".to_string(), b"theirs".to_vec()),
        ]);
        let text = StagedPublish::Create
            .publish(&mut p, "/m.tmp", "/m.tsv")
            .await
            .unwrap_err();
        assert!(matches!(text, ProviderError::AlreadyExists(_)), "{text}");
        assert!(text.to_string().contains("nothing was published"), "{text}");
        assert!(p.replaces.is_empty(), "{:?}", p.replaces);
        assert_eq!(
            p.files.get("/m.tsv").map(Vec::as_slice),
            Some(&b"theirs"[..])
        );
        assert_eq!(p.files.get("/m.tmp").map(Vec::as_slice), Some(&b"ours"[..]));

        p.files.remove("/m.tsv");
        StagedPublish::Create
            .publish(&mut p, "/m.tmp", "/m.tsv")
            .await
            .expect("a free name");
        assert_eq!(
            p.files,
            HashMap::from([("/m.tsv".to_string(), b"ours".to_vec())])
        );
        assert!(p.replaces.is_empty(), "{:?}", p.replaces);
    }
}

/// A local HTTP endpoint that accepts every connection and never answers,
/// the shape of a server that hangs after `accept()`. The accepted sockets
/// stay open for the life of the test process, so a client sees no reset.
#[cfg(test)]
pub(crate) fn mute_http_endpoint() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a mute listener");
    let url = format!(
        "http://{}/",
        listener.local_addr().expect("listener address")
    );
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    url
}

/// A local HTTP endpoint that answers `200` with a `Content-Length` of 1000,
/// sends the first 7 bytes of the body and then goes quiet, the shape of a
/// download whose server stalls halfway. The sockets are held like the mute
/// endpoint's, so a client sees no reset.
#[cfg(test)]
pub(crate) fn stalled_body_endpoint() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a stalling listener");
    let url = format!(
        "http://{}/",
        listener.local_addr().expect("listener address")
    );
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for mut stream in listener.incoming().flatten() {
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\npartial");
            let _ = stream.flush();
            held.push(stream);
        }
    });
    url
}

#[cfg(test)]
mod http_send_error_tests {
    use super::*;
    use std::time::Duration;

    async fn failed_send(url: &str, read_timeout: Duration) -> reqwest::Error {
        // The providers' own limit: a read timeout, not a total one.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(read_timeout)
            .build()
            .expect("client");
        client
            .get(url)
            .send()
            .await
            .expect_err("the request must fail")
    }

    #[tokio::test]
    async fn a_request_that_gets_no_reply_is_a_timeout_whatever_the_site_calls_it() {
        let e = failed_send(&mute_http_endpoint(), Duration::from_millis(300)).await;
        let mapped = http_send_error(e, |e| ProviderError::ConnectionFailed(e.to_string()));
        assert!(matches!(mapped, ProviderError::Timeout), "{mapped:?}");
    }

    #[tokio::test]
    async fn a_refused_connection_keeps_the_sites_own_error() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/", closed.local_addr().expect("address"));
        drop(closed);
        // reqwest starts its read timeout when the request is sent, so it
        // covers the connect too, and Windows answers a connect to a closed
        // localhost port only after about 2 s of SYN retries: a read timeout
        // shorter than that turns the refusal into a timeout there. The
        // providers' own read timeout is far longer than that wait.
        let e = failed_send(&url, Duration::from_secs(30)).await;
        let mapped = http_send_error(e, |e| ProviderError::ConnectionFailed(e.to_string()));
        assert!(
            matches!(mapped, ProviderError::ConnectionFailed(_)),
            "{mapped:?}"
        );
    }

    /// A body that stops coming is the same timeout as an answer that never
    /// came: the limited reader used to file it as `TransferFailed`.
    #[tokio::test]
    async fn a_body_that_stops_coming_is_a_timeout() {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_millis(300))
            .build()
            .expect("client");
        let response = client
            .get(stalled_body_endpoint())
            .send()
            .await
            .expect("the head arrives");
        let read = response_bytes_with_limit(response, 1 << 20).await;
        assert!(matches!(read, Err(ProviderError::Timeout)), "{read:?}");
    }

    #[test]
    fn a_wrapper_passes_a_timeout_through_and_wraps_the_rest() {
        let wrap = |e: ProviderError| ProviderError::AuthenticationFailed(format!("step: {e}"));
        assert!(matches!(
            keep_timeout(ProviderError::Timeout, wrap),
            ProviderError::Timeout
        ));
        let wrapped = keep_timeout(ProviderError::ConnectionFailed("refused".into()), wrap);
        assert!(
            matches!(&wrapped, ProviderError::AuthenticationFailed(m) if m.contains("refused")),
            "{wrapped:?}"
        );
    }
}

/// The class behind `http_send_error`: no provider maps the result of a
/// request or of a body read with a plain `map_err`, which files a timeout
/// under the call site's own variant. Read from the sources, so a new
/// provider written the old way fails here instead of in a script that
/// waited 30 minutes for an exit code that says "connection refused".
#[cfg(test)]
mod http_timeout_class_tests {
    use std::path::Path;

    /// Mappers that already classify a timeout, by name.
    const CLASSIFYING: &[&str] = &[
        "http_send_error",
        "timed_out_or",
        "send_error",
        "connect_send_error",
        "map_reqwest_error",
        // A range window's request and body: built on `http_send_error`, plus
        // a body cut by a dropped connection, so the window is resumed from
        // its mark.
        "range_read_error",
    ];

    /// Files outside the class, and why. Their errors never become a
    /// `ProviderError`: the GitHub device flow and OAuth 1 sign-in return a
    /// `String` to the interactive sign-in dialog, and OAuth 2 hands its
    /// error to the `oauth2` crate's own type.
    const OUTSIDE: &[&str] = &["github/auth.rs", "oauth1.rs", "oauth2.rs"];

    fn sources(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read providers dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// The index of the quote that closes a character literal opening at
    /// `quote` (`'"'`, `'('`, `'\''`, `'\u{2014}'`), or `None` for a lifetime
    /// (`'a`, `'static`), which has no closing quote.
    fn char_literal_end(s: &[u8], quote: usize) -> Option<usize> {
        let first = *s.get(quote + 1)?;
        let close = if first == b'\\' {
            (quote + 3..s.len().min(quote + 12)).find(|&i| s[i] == b'\'')?
        } else {
            // One character, which in UTF-8 takes up to four bytes.
            quote
                + 1
                + std::str::from_utf8(&s[quote + 1..s.len().min(quote + 5)])
                    .or_else(|e| std::str::from_utf8(&s[quote + 1..quote + 1 + e.valid_up_to()]))
                    .ok()?
                    .chars()
                    .next()?
                    .len_utf8()
        };
        (s.get(close) == Some(&b'\'')).then_some(close)
    }

    /// Index just past the parenthesis that closes the one at `open`. String
    /// and character literals are skipped, so a `"("` or a `'"'` inside the
    /// call does not move the count. Raw strings are read as plain ones, which
    /// is wrong only for a raw string that ends in a backslash.
    fn past_close(s: &[u8], open: usize) -> usize {
        past_close_pair(s, open, b'(', b')')
    }

    /// [`past_close`] for any pair of delimiters, braces included.
    fn past_close_pair(s: &[u8], open: usize, opening: u8, closing: u8) -> usize {
        let mut depth = 0usize;
        let mut i = open;
        while i < s.len() {
            match s[i] {
                b'"' => {
                    i += 1;
                    while i < s.len() && s[i] != b'"' {
                        if s[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b'\'' => {
                    if let Some(end) = char_literal_end(s, i) {
                        i = end;
                    }
                }
                b if b == opening => depth += 1,
                b if b == closing => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        s.len()
    }

    #[test]
    fn the_scan_skips_literals_that_hold_a_parenthesis_or_a_quote() {
        let call = br#"f(a, '(', b'"', "x)", 'static_lifetime, '\u{29}', ')') tail"#;
        let end = past_close(call, 1);
        assert_eq!(&call[..end], &call[..call.len() - " tail".len()]);
    }

    #[test]
    fn no_provider_maps_a_request_failure_without_classifying_a_timeout() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
        let mut files = Vec::new();
        sources(&root, &mut files);
        let request = regex::Regex::new(
            r"\.(?:send|text|bytes|chunk|json(?:::<[^()]*?>)?)\(\)|\bsend_with_retry(?:_replayable)?\(|\.execute\(",
        )
        .expect("regex");
        // The mapper is read after the `.await` and after any calls that keep
        // the error as it is (`.map(|b| b.to_vec())`, `.and_then(..)`, a log
        // in `.inspect_err(..)`): `get_raw_bytes` of the GitHub client hid its
        // `map_err` behind a `.map` and filed a body timeout as a network
        // error. A call that changes the error ends the chain.
        let awaited = regex::Regex::new(r"^\s*\.await").expect("regex");
        let keeps_error =
            regex::Regex::new(r"^\s*\.(?:map|and_then|inspect|inspect_err)\(").expect("regex");
        let then_map_err = regex::Regex::new(r"^\s*\.map_err\(").expect("regex");
        let mut plain = Vec::new();
        for file in &files {
            let relative = file
                .strip_prefix(&root)
                .expect("under providers")
                .to_string_lossy()
                .replace('\\', "/");
            if OUTSIDE.contains(&relative.as_str()) {
                continue;
            }
            let source = std::fs::read_to_string(file).expect("read source");
            let bytes = source.as_bytes();
            for found in request.find_iter(&source) {
                let end = if found.as_str().ends_with("()") {
                    found.end()
                } else {
                    past_close(bytes, found.end() - 1)
                };
                let Some(wait) = awaited.find(&source[end..]) else {
                    continue;
                };
                let mut end = end + wait.end();
                while let Some(call) = keeps_error.find(&source[end..]) {
                    end = past_close(bytes, end + call.end() - 1);
                }
                let Some(map) = then_map_err.find(&source[end..]) else {
                    continue;
                };
                let open = end + map.end() - 1;
                let mapper = &source[open..past_close(bytes, open)];
                if !CLASSIFYING.iter().any(|name| mapper.contains(name)) {
                    let line = source[..found.start()].matches('\n').count() + 1;
                    plain.push(format!("{relative}:{line}"));
                }
            }
        }
        assert!(
            plain.is_empty(),
            "map_err on a request or body read that files a timeout under another variant \
             (use `map_http_err`, see `http_send_error`): {plain:?}"
        );
    }

    /// Requests whose failure is handled by a `match` arm and deliberately
    /// never becomes a `ProviderError`, by file and enclosing function, and
    /// why. A best-effort cleanup or discovery logs and gives up; a probe
    /// falls back to the path that reports its own failure.
    const ARM_OUTSIDE: &[(&str, &str)] = &[
        // A failed read of a copy monitor, a timeout included, is one of the
        // unreadable reads the wait allows; the wait's own end says whether
        // the copy finished, not the request's error.
        ("onedrive.rs", "wait_for_copy_monitor"),
        // Logs and moves on; the upload it follows has already succeeded.
        ("onedrive.rs", "purge_old_versions"),
        // Optional discovery: the listing goes on without team folders.
        ("zoho_workdrive.rs", "fetch_team_folders"),
        // A probe: on any failure the v2 sign-in runs and reports its own.
        ("swift.rs", "detect_auth_version"),
        // An opportunistic probe: the provider's own download reports.
        ("multi_thread.rs", "try_http_concurrent_range_download"),
        // A reason string for "did the object change", not an error.
        ("multi_thread.rs", "http_range_source_moved"),
        // The answer to a copy, or to the end of an upload in parts, that the
        // server already took (a 2xx): a body that cannot be read, a timeout
        // included, leaves it unconfirmed. The destination is read, and an
        // object not seen there is `applied_unconfirmed`: a plain `Timeout`
        // would be sent again. Any other status is the error.
        ("s3.rs", "copy_object_single_detailed"),
        ("s3.rs", "complete_multipart_upload_answered"),
        // The server answered the request for a share link: when the body
        // cannot be read, a timeout included, the link may exist, and the
        // error says so. A plain `Timeout` would be sent again and make
        // another link.
        ("immich.rs", "create_share_link"),
        ("zoho_workdrive.rs", "send_share_link"),
    ];

    /// The body of the arm that starts at `start` (just past its `=>`): a
    /// block, or an expression up to the comma or brace that ends it.
    fn arm_body(s: &[u8], start: usize) -> &[u8] {
        let mut i = start;
        while i < s.len() && s[i].is_ascii_whitespace() {
            i += 1;
        }
        if s.get(i) == Some(&b'{') {
            return &s[i..past_close_brace(s, i)];
        }
        let begin = i;
        let mut depth = 0usize;
        while i < s.len() {
            match s[i] {
                b'"' => {
                    i += 1;
                    while i < s.len() && s[i] != b'"' {
                        if s[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        &s[begin..i]
    }

    fn past_close_brace(s: &[u8], open: usize) -> usize {
        past_close_pair(s, open, b'{', b'}')
    }

    #[test]
    fn an_arm_body_ends_at_its_comma_or_block() {
        let arms = br#"{ Err(e) => f(e, "a,b"), Ok(r) => r }"#;
        let start = arms.windows(2).position(|w| w == b"=>").unwrap() + 2;
        assert_eq!(arm_body(arms, start), br#"f(e, "a,b")"#);
        let block = b"{ Err(e) => { g(e); continue; } Ok(r) => r }";
        let start = block.windows(2).position(|w| w == b"=>").unwrap() + 2;
        assert_eq!(arm_body(block, start), b"{ g(e); continue; }");
    }

    /// The reads of one `read_range` body, each judged by itself (offsets
    /// into the body).
    #[derive(Debug, Default, PartialEq)]
    struct RangedReads {
        /// Requests whose error goes through `range_read_error` and then to
        /// the caller as it is (`?`).
        requests: Vec<usize>,
        /// Body reads whose error does the same, and windows read with
        /// `ranged_read_window`, whose error goes to the caller as it is.
        bodies: Vec<usize>,
        /// Every other read: a mapper that files a dropped connection as a
        /// hard failure (before `range_read_error` or after it), the
        /// whole-object reader, or a shape the scan cannot follow (a `match`
        /// or an `if let` on the read, a request not awaited where it is
        /// made). The scan cannot tell what such a shape does with the
        /// error, so it does not pass it.
        plain: Vec<usize>,
    }

    fn ranged_reads(body: &str) -> RangedReads {
        let read = regex::Regex::new(
            r"\.(?:send|text|bytes|chunk|json(?:::<[^()]*?>)?)\(\)|\bsend_with_retry(?:_replayable)?\(|\.execute\(",
        )
        .expect("regex");
        let awaited = regex::Regex::new(r"^\s*\.await").expect("regex");
        let keeps_error =
            regex::Regex::new(r"^\s*\.(?:map|and_then|inspect|inspect_err)\(").expect("regex");
        let mapped = regex::Regex::new(r"^\s*\.(?:map_err|map_http_err)\(").expect("regex");
        let propagated = regex::Regex::new(r"^\s*\?").expect("regex");
        // The text of an error status, read for its message: its error
        // cannot leave the call.
        let dropped = regex::Regex::new(
            r"^\s*\.(?:unwrap_or_default\(\)|unwrap_or\(|unwrap_or_else\(|ok\(\))",
        )
        .expect("regex");
        // Spelled in two pieces so this test is not one of its own matches.
        let whole = concat!("response_bytes", "_with_limit(");
        // The shared window reader maps its own body (`range_read_error`):
        // its result has to reach the caller, by `?` or as the value of
        // the block it ends.
        let shared = concat!("ranged_read", "_window(");
        let block_value = regex::Regex::new(r"^\s*\}").expect("regex");
        let bytes = body.as_bytes();
        // Past the calls that keep the error as it is, the error has to go
        // to the caller: a classified error converted again is lost.
        let reaches_caller = |mut end: usize| {
            while let Some(call) = keeps_error.find(&body[end..]) {
                end = past_close(bytes, end + call.end() - 1);
            }
            propagated.is_match(&body[end..])
        };
        let mut reads = RangedReads::default();
        reads
            .plain
            .extend(body.match_indices(whole).map(|(at, _)| at));
        for (at, _) in body.match_indices(shared) {
            let end = past_close(bytes, at + shared.len() - 1);
            let kept = awaited.find(&body[end..]).is_some_and(|wait| {
                let end = end + wait.end();
                reaches_caller(end) || block_value.is_match(&body[end..])
            });
            if kept {
                reads.bodies.push(at);
            } else {
                reads.plain.push(at);
            }
        }
        for found in read.find_iter(body) {
            let text = found.as_str();
            let request =
                text.starts_with(".send") || text.starts_with("send_with") || text == ".execute(";
            let end = if text.ends_with("()") {
                found.end()
            } else {
                past_close(bytes, found.end() - 1)
            };
            let Some(wait) = awaited.find(&body[end..]) else {
                // A body helper of another type (`str::bytes`) is no read; a
                // request whose future is awaited elsewhere is one the scan
                // cannot follow.
                if request {
                    reads.plain.push(found.start());
                }
                continue;
            };
            let mut end = end + wait.end();
            while let Some(call) = keeps_error.find(&body[end..]) {
                end = past_close(bytes, end + call.end() - 1);
            }
            if dropped.is_match(&body[end..]) {
                continue;
            }
            let kept = mapped.find(&body[end..]).is_some_and(|map| {
                let open = end + map.end() - 1;
                let close = past_close(bytes, open);
                body[open..close].contains("range_read_error") && reaches_caller(close)
            });
            match (kept, request) {
                (true, true) => reads.requests.push(found.start()),
                (true, false) => reads.bodies.push(found.start()),
                (false, _) => reads.plain.push(found.start()),
            }
        }
        reads
    }

    /// The scan judges each read by itself, up to where its error leaves. A
    /// request handled by a `match` passed it while the body read of the same
    /// provider was classified, with an arm that kept the timeout and filed
    /// the dropped connection as a hard failure; then a capped body read
    /// passed it on its name alone, with its error converted again to
    /// `TransferFailed`. The reads are spelled through constants so that
    /// these lines are not reads of this file for the other scans.
    #[test]
    fn the_ranged_read_scan_judges_every_read_by_itself() {
        const SEND: &str = concat!(".se", "nd()");
        const BYTES: &str = concat!(".by", "tes()");
        const TEXT: &str = concat!(".te", "xt()");
        let counts =
            |reads: &RangedReads| (reads.requests.len(), reads.bodies.len(), reads.plain.len());
        let classified = format!(
            "let resp = client.get(url){SEND}.await.map_err(super::multi_thread::range_read_error)?;
             let body = resp{BYTES}.await.map_err(super::multi_thread::range_read_error)?;"
        );
        assert_eq!(counts(&ranged_reads(&classified)), (1, 1, 0));
        let by_hand = format!(
            "let resp = match client.get(url){SEND}.await {{
                 Ok(resp) => resp,
                 Err(e) => return Err(super::http_send_error(e, |e| {{
                     ProviderError::TransferFailed(e.to_string())
                 }})),
             }};
             let body = super::{}resp, offset, len, \"x\", path).await?;",
            concat!("ranged_read", "_window(")
        );
        assert_eq!(counts(&ranged_reads(&by_hand)), (0, 1, 1));
        let hard = format!(
            "resp{BYTES}.await.map_http_err(|e| ProviderError::TransferFailed(e.to_string()))?"
        );
        assert_eq!(counts(&ranged_reads(&hard)), (0, 0, 1));
        let whole = concat!("super::response_bytes", "_with_limit(resp, MAX).await?");
        assert_eq!(counts(&ranged_reads(whole)), (0, 0, 1));
        let deferred = format!("let pending = client.get(url){SEND}; timeout(wait, pending).await");
        assert_eq!(counts(&ranged_reads(&deferred)), (0, 0, 1));
        let status = format!("let text = resp{TEXT}.await.unwrap_or_default();");
        assert_eq!(ranged_reads(&status), RangedReads::default());
        let capped_again = format!(
            "let bytes = super::{}resp, offset, len, \"x\", path)
                 .await
                 .map_err(|e| ProviderError::TransferFailed(e.to_string()))?;",
            concat!("ranged_read", "_window(")
        );
        assert_eq!(counts(&ranged_reads(&capped_again)), (0, 0, 1));
        let capped_kept = format!(
            "let bytes = super::{}resp, offset, len, \"x\", path).await.map(|b| b.len())?;",
            concat!("ranged_read", "_window(")
        );
        assert_eq!(counts(&ranged_reads(&capped_kept)), (0, 1, 0));
        let mapped_again = format!(
            "resp{BYTES}.await.map_err(super::multi_thread::range_read_error)
                 .map_err(|e| ProviderError::TransferFailed(e.to_string()))?"
        );
        assert_eq!(counts(&ranged_reads(&mapped_again)), (0, 0, 1));
    }

    /// The class behind `range_read_error`: inside the `read_range` of every
    /// provider, a request or a body read is mapped with `range_read_error`,
    /// and a window is read with `ranged_read_window`, so a window
    /// the connection drops is resumed from its mark instead of failing the
    /// download. B2 and Koofr filed a request with no answer as
    /// `ConnectionFailed` / `TransferFailed`, and every HTTP provider filed a
    /// body cut halfway as a hard failure. A request sent through a
    /// provider's own sender (WebDAV, S3, Azure) is not seen here: that
    /// sender files it as a `NetworkError`, and the provider's
    /// `a_window_the_connection_drops_is_recoverable` reads through it.
    #[test]
    fn every_ranged_read_keeps_a_dropped_connection_resumable() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
        let mut files = Vec::new();
        sources(&root, &mut files);
        // Spelled in two pieces so this test is not one of its own matches.
        let signature = concat!("async fn ", "read_range(");
        let mut plain = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for file in &files {
            let relative = file
                .strip_prefix(&root)
                .expect("under providers")
                .to_string_lossy()
                .replace('\\', "/");
            let source = std::fs::read_to_string(file).expect("read source");
            for (at, _) in source.match_indices(signature) {
                let open = at + source[at..].find('{').expect("a body");
                let body = &source[open..past_close_brace(source.as_bytes(), open)];
                let line_of = |offset: usize| source[..open + offset].matches('\n').count() + 1;
                let reads = ranged_reads(body);
                plain.extend(
                    reads
                        .plain
                        .iter()
                        .map(|&offset| format!("{relative}:{}", line_of(offset))),
                );
                if !reads.requests.is_empty() {
                    seen.insert((relative.clone(), "request"));
                }
                if !reads.bodies.is_empty() {
                    seen.insert((relative.clone(), "body"));
                }
            }
        }
        assert!(
            plain.is_empty(),
            "a ranged read that files a dropped connection as a hard failure, or that the scan \
             cannot follow (map it with `multi_thread::range_read_error`, read a capped body \
             with `ranged_read_window`): {plain:?}"
        );
        // The scan has to see each read it is about: a request moved into a
        // helper it does not read would pass on nothing. WebDAV, S3 and Azure
        // send through their own sender.
        for (file, kind) in [
            ("azure.rs", "body"),
            ("b2.rs", "request"),
            ("b2.rs", "body"),
            ("cloudinary.rs", "request"),
            ("cloudinary.rs", "body"),
            ("imagekit.rs", "request"),
            ("imagekit.rs", "body"),
            ("koofr.rs", "request"),
            ("koofr.rs", "body"),
            ("s3.rs", "body"),
            ("uploadcare.rs", "request"),
            ("uploadcare.rs", "body"),
            ("webdav.rs", "body"),
        ] {
            assert!(
                seen.contains(&(file.to_string(), kind)),
                "no classified {kind} seen in the read_range of {file}: {seen:?}"
            );
        }
    }

    /// A ranged read never reads its whole answer: a server that ignores the
    /// range sends the whole object, and a `read_range` that read it whole
    /// before cutting the window out (Azure, Cloudinary and ImageKit did, up
    /// to the in-memory cap) buffered the object for a small probe. Every
    /// HTTP `read_range` reads through `ranged_read_window`; S3 reads its
    /// window in chunks and refuses the first byte past it.
    #[test]
    fn no_ranged_read_reads_its_whole_answer() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
        let mut files = Vec::new();
        sources(&root, &mut files);
        // Spelled in pieces so this test is not one of its own matches.
        let signature = concat!("async fn ", "read_range(");
        // The text of an error status, read for its message, is not the
        // window and is left out.
        let whole = [
            concat!(".bytes", "()"),
            concat!("bytes", "_stream("),
            concat!("response_bytes", "_with_limit("),
        ];
        let chunked = concat!(".chunk", "()");
        let mut found = Vec::new();
        let mut shared = std::collections::BTreeSet::new();
        for file in &files {
            let relative = file
                .strip_prefix(&root)
                .expect("under providers")
                .to_string_lossy()
                .replace('\\', "/");
            let source = std::fs::read_to_string(file).expect("read source");
            for (at, _) in source.match_indices(signature) {
                let open = at + source[at..].find('{').expect("a body");
                let body = &source[open..past_close_brace(source.as_bytes(), open)];
                let line = source[..at].matches('\n').count() + 1;
                for read in whole {
                    if body.contains(read) {
                        found.push(format!("{relative}:{line} {read}"));
                    }
                }
                if body.contains(chunked) && relative != "s3.rs" {
                    found.push(format!("{relative}:{line} {chunked}"));
                }
                if body.contains(concat!("ranged_read", "_window(")) {
                    shared.insert(relative.clone());
                }
            }
        }
        assert!(
            found.is_empty(),
            "a read_range that reads more than its window (read it with `ranged_read_window`): {found:?}"
        );
        for file in [
            "azure.rs",
            "b2.rs",
            "cloudinary.rs",
            "imagekit.rs",
            "koofr.rs",
            "uploadcare.rs",
            "webdav.rs",
        ] {
            assert!(
                shared.contains(file),
                "the read_range of {file} does not read through ranged_read_window: {shared:?}"
            );
        }
    }

    /// The same class in a second shape: the request is the scrutinee of a
    /// `match` (or an `if let`) and its `Err(e)` arm handles the error by
    /// hand. Filen's chunk download kept only the error's text, Yandex's
    /// chunked PUT and Internxt's start-upload filed a timeout as
    /// `TransferFailed` / `ServerError`; the `map_err` scan above never saw
    /// them. An arm passes when it classifies (a name from `CLASSIFYING`, or
    /// `is_timeout`) or hands the error on unchanged.
    #[test]
    fn no_provider_handles_a_failed_request_without_classifying_a_timeout() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
        let mut files = Vec::new();
        sources(&root, &mut files);
        let request = regex::Regex::new(
            r"\.(?:send|text|bytes|chunk|json(?:::<[^()]*?>)?)\(\)|\bsend_with_retry(?:_replayable)?\(|\.execute\(",
        )
        .expect("regex");
        let awaited = regex::Regex::new(r"^\s*\.await").expect("regex");
        let keeps_error =
            regex::Regex::new(r"^\s*\.(?:map|and_then|inspect|inspect_err)\(").expect("regex");
        let opens_block = regex::Regex::new(r"^\s*\{").expect("regex");
        let err_arm = regex::Regex::new(r"Err\((\w+)\)\s*=>").expect("regex");
        let enclosing = regex::Regex::new(r"\bfn\s+(\w+)").expect("regex");
        let mut plain = Vec::new();
        for file in &files {
            let relative = file
                .strip_prefix(&root)
                .expect("under providers")
                .to_string_lossy()
                .replace('\\', "/");
            if OUTSIDE.contains(&relative.as_str()) {
                continue;
            }
            let source = std::fs::read_to_string(file).expect("read source");
            let bytes = source.as_bytes();
            for found in request.find_iter(&source) {
                let end = if found.as_str().ends_with("()") {
                    found.end()
                } else {
                    past_close(bytes, found.end() - 1)
                };
                let Some(wait) = awaited.find(&source[end..]) else {
                    continue;
                };
                let mut end = end + wait.end();
                while let Some(call) = keeps_error.find(&source[end..]) {
                    end = past_close(bytes, end + call.end() - 1);
                }
                let Some(open) = opens_block.find(&source[end..]) else {
                    continue;
                };
                let open = end + open.end() - 1;
                let block = &source[open..past_close_brace(bytes, open)];
                let function = enclosing
                    .captures_iter(&source[..found.start()])
                    .last()
                    .map(|c| c[1].to_string())
                    .unwrap_or_default();
                if ARM_OUTSIDE
                    .iter()
                    .any(|(f, name)| *f == relative && *name == function)
                {
                    continue;
                }
                for arm in err_arm.captures_iter(block) {
                    let name = &arm[1];
                    let body = String::from_utf8_lossy(arm_body(
                        block.as_bytes(),
                        arm.get(0).expect("whole match").end(),
                    ))
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                    let classifies =
                        CLASSIFYING.iter().any(|c| body.contains(c)) || body.contains("is_timeout");
                    let handed_on = body == format!("Err({name})")
                        || body == format!("return Err({name})")
                        || body == format!("return Err({name});");
                    if !classifies && !handed_on {
                        let line = source[..found.start()].matches('\n').count() + 1;
                        plain.push(format!("{relative}:{line} ({function})"));
                    }
                }
            }
        }
        assert!(
            plain.is_empty(),
            "a request failure handled in a match arm that files a timeout under another \
             variant (classify it with `http_send_error`, or list the site in ARM_OUTSIDE \
             with the reason): {plain:?}"
        );
    }

    /// The other side of the class: `map_http_err` only where a timeout can
    /// happen. Building a request or a client, and naming a multipart part's
    /// type, fail before anything is sent, so the timeout branch there would
    /// only tell the reader a story that cannot happen.
    #[test]
    fn no_provider_classifies_a_timeout_where_nothing_was_sent() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/providers");
        let mut files = Vec::new();
        sources(&root, &mut files);
        let offline = regex::Regex::new(
            r"(?:\.build\(\)|\.mime_str\((?:[^()]|\([^()]*\))*\))\s*\.map_http_err\(",
        )
        .expect("regex");
        let mut misplaced = Vec::new();
        for file in &files {
            let source = std::fs::read_to_string(file).expect("read source");
            for found in offline.find_iter(&source) {
                let relative = file.strip_prefix(&root).expect("under providers");
                let line = source[..found.start()].matches('\n').count() + 1;
                misplaced.push(format!("{}:{line}", relative.display()));
            }
        }
        assert!(
            misplaced.is_empty(),
            "map_http_err where nothing was sent yet (use `map_err`): {misplaced:?}"
        );
    }
}

#[cfg(test)]
mod connect_secret_tests {
    use super::*;

    #[test]
    fn a_known_secret_is_removed_in_plain_and_percent_encoded_form() {
        let secrets = vec!["fixture-pw-9911".to_string(), "fixture+pw/99".to_string()];
        let text = "421 fixture-pw-9911 and fixture%2Bpw%2F99 and fixture%2Bpw/99 are all echoes";
        let clean = redact_secret_values(text, &secrets);
        assert_eq!(
            clean,
            "421 [REDACTED] and [REDACTED] and [REDACTED] are all echoes"
        );
    }

    /// CodeRabbit on #1794: a password of up to three characters stayed in the
    /// error. Its letters in other words are no sign of it.
    #[test]
    fn an_error_with_a_short_password_in_it_is_not_shown() {
        let shown = |text: &str, secret: &str| {
            let secrets = [secret.to_string(), "fixture-pw-9911".to_string()];
            let clean = redact_secret_values(text, &secrets);
            assert_eq!(sanitize_connect_error(text, &secrets), clean, "{text}");
            clean
        };
        for (text, secret) in [
            ("421 go away abc", "abc"),
            ("421 abc: go away", "abc"),
            ("421 abcabc and 'abc'", "abc"),
            ("421 go away a%2Fb", "a/b"),
            ("421 go away xa-a-a", "a-a"),
            ("421 go away p$$", "$$"),
        ] {
            assert_eq!(shown(text, secret), SHORT_SECRET_IN_ERROR, "{text}");
        }
        let refused = shown("Authentication failed: 530 no abc", "abc");
        assert!(!refused.contains("abc") && !refused.contains("530"));
        assert!(crate::ai::safe_tool_error(&refused).contains("refused the sign-in"));
        for (text, secret) in [
            ("421 abcd is no word of it", "abc"),
            ("421 go away", ""),
            ("421 ABC", "abc"),
        ] {
            assert_eq!(shown(text, secret), text, "{secret}");
        }
        assert_eq!(shown("421 abcfixture-pw-9911", "abc"), "421 abc[REDACTED]");
    }

    /// Greptile and CodeRabbit on #1794: a secret that is part of a label took
    /// the label apart, and the credential behind it stayed.
    #[test]
    fn a_secret_in_a_label_does_not_hide_the_credential_behind_it() {
        for (secret, text) in [
            ("api-key", "401 x-api-key: FIXTURE-TOKEN refused"),
            ("authorization", "401 Authorization: Basic FIXTURE-TOKEN"),
            ("Bearer", "401 Bearer FIXTURE-TOKEN-0123456789 refused"),
            ("key=", "GET /list?key=FIXTURE-TOKEN refused"),
        ] {
            let secrets = [secret.to_string()];
            for clean in [
                redact_secret_values(text, &secrets),
                sanitize_connect_error(text, &secrets),
            ] {
                assert!(!clean.contains("FIXTURE-TOKEN"), "{secret}: {clean}");
                assert!(clean.contains("[REDACTED]"), "{secret}: {clean}");
            }
        }
    }

    /// A rule ends at a space or at `&`, and a password can have both.
    #[test]
    fn a_secret_a_rule_would_cut_goes_whole() {
        for (secret, text) in [
            (
                "first second third",
                "401 x-api-key: first second third refused",
            ),
            ("a?key=b&second third", "530 no a?key=b&second third here"),
            (
                "first sk-0123456789abcdefghijklm second",
                "530 first sk-0123456789abcdefghijklm second",
            ),
        ] {
            let clean = redact_secret_values(text, &[secret.to_string()]);
            for word in ["first", "second", "third"] {
                assert!(!clean.contains(word), "{secret}: {clean}");
            }
        }
    }

    /// The cut to the first line and to its length comes last.
    #[test]
    fn a_connection_error_is_cut_after_its_secrets() {
        let secret = "FIXTURE-first\nFIXTURE-second".to_string();
        let error = format!("{} {secret} end", "x".repeat(20));
        let clean = sanitize_connect_error(&error, &[secret]);
        assert_eq!(clean, format!("{} [REDACTED] end", "x".repeat(20)));

        let long = format!("{} FIXTURE-PASSWORD-0123456789 end", "x".repeat(190));
        let clean = sanitize_connect_error(&long, &["FIXTURE-PASSWORD-0123456789".to_string()]);
        assert!(!clean.contains("FIXTURE"), "{clean}");
        let long = format!("{} sk-0123456789abcdefghijklmnop end", "x".repeat(190));
        assert!(!sanitize_api_error(&long).contains("sk-"));
    }

    #[test]
    fn text_without_a_known_secret_is_identical() {
        let text = "421 service unavailable, retry after 30 seconds";
        assert_eq!(
            redact_secret_values(text, &["fixture-pw-9911".to_string()]),
            text
        );
        assert_eq!(redact_secret_values(text, &[]), text);
    }

    #[test]
    fn config_secrets_cover_the_password_and_secret_extra_values_only() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("session_token".to_string(), "session-value-77".to_string());
        extra.insert("bucket".to_string(), "ordinary-bucket".to_string());
        let config = ProviderConfig {
            name: "fixture".to_string(),
            provider_type: ProviderType::S3,
            host: "127.0.0.1".to_string(),
            port: Some(9000),
            username: Some("user".to_string()),
            password: Some("fixture-pw-9911".to_string()),
            initial_path: None,
            extra,
        };
        let values = config_secret_values(&config);
        let clean = redact_secret_values(
            "echo fixture-pw-9911, session-value-77, ordinary-bucket",
            &values,
        );
        assert_eq!(clean, "echo [REDACTED], [REDACTED], ordinary-bucket");

        // A Telnyx profile saved before its preset holds the API key as its
        // user name.
        let telnyx = ProviderConfig {
            host: "https://us-central-1.telnyxcloudstorage.com".to_string(),
            username: Some("KEY-FIXTURE-0011".to_string()),
            password: None,
            extra: std::collections::HashMap::new(),
            ..config
        };
        assert_eq!(config_secret_values(&telnyx), ["KEY-FIXTURE-0011"]);
    }

    /// CodeRabbit on #1794: Google Drive cuts what the server said to 200
    /// characters before anyone compares it with the token.
    #[test]
    fn a_token_the_provider_cut_in_half_is_not_shown() {
        let token = "opaque-token-0123456789".repeat(4);
        let secrets = [token.clone()];
        for shown in [8, 60] {
            let body = format!("{} {token}", "a".repeat(200 - shown));
            let cut = sanitize_api_error(&body);
            assert!(cut.contains(&token[..8]), "setup: {cut}");
            let error = format!("About failed 500: {cut} [retry]");
            let clean = redact_secret_values(&error, &secrets);
            assert!(clean.ends_with(" [REDACTED]... [retry]"), "{clean}");
            assert!(!clean.contains("opaque"), "{clean}");
        }
        let text = "opaque... reading the folder...";
        assert_eq!(redact_secret_values(text, &secrets), text);
    }
}

#[cfg(test)]
mod folder_chain_tests {
    use super::probe_fake::ProbeFake;
    use super::*;

    /// A folder put into one that exists costs one request; the levels
    /// above are walked only when the parent is missing.
    #[tokio::test]
    async fn a_folder_chain_starts_from_the_deepest_folder() {
        let mut fake = ProbeFake::new().with_folders(&["/a", "/a/b"]);
        create_folder_chain(&mut fake, "/a/b/c", true)
            .await
            .unwrap();
        assert_eq!(fake.writes, vec!["mkdir /a/b/c"]);

        let mut fake = ProbeFake::new().with_folders(&["/a", "/a/b", "/a/b/c"]);
        create_folder_chain(&mut fake, "/a/b/c", true)
            .await
            .unwrap();
        assert_eq!(fake.writes, vec!["mkdir /a/b/c"]);

        let mut fake = ProbeFake::new().with_folders(&["/a"]);
        create_folder_chain(&mut fake, "/a/b/c", true)
            .await
            .unwrap();
        assert_eq!(
            fake.writes,
            vec!["mkdir /a/b/c", "mkdir /a", "mkdir /a/b", "mkdir /a/b/c"]
        );
        assert!(fake.has_folder("/a/b/c"));
    }

    /// A refusal that is not a missing parent stops a strict chain at the
    /// folder it was for; a lenient one goes on to the next level.
    #[tokio::test]
    async fn a_strict_folder_chain_reports_the_folder_that_failed() {
        let mut fake = ProbeFake::new().with_folders(&[]);
        fake.refuse_mkdir = Some("/a".into());
        let (folder, error) = create_folder_chain(&mut fake, "/a/b", true)
            .await
            .unwrap_err();
        assert_eq!(folder, "/a");
        assert!(
            matches!(error, ProviderError::PermissionDenied(_)),
            "{error:?}"
        );

        let mut fake = ProbeFake::new().with_folders(&[]);
        fake.refuse_mkdir = Some("/a".into());
        create_folder_chain(&mut fake, "/a/b", false).await.unwrap();
    }
}
