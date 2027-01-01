// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Cross-profile transfer engine: MVP backend.
//!
//! Copies files between two remote profiles using a local temp-file bridge.
//! No destructive operations (no delete, no move, no sync).

use crate::delta_sync_rsync::{try_delta_transfer, SyncDirection};
use crate::providers::{ProviderError, StorageProvider};
use crate::sync_core::{refused_transfer, walk_path_key, WalkScope, WalkStep};
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// Maximum BFS scan depth: consistent with CLI's MAX_SCAN_DEPTH.
const MAX_SCAN_DEPTH: usize = 100;
/// Maximum entries to collect: consistent with CLI's MAX_SCAN_ENTRIES.
const MAX_SCAN_ENTRIES: usize = 500_000;

// ── Request / Plan / Result structs ────────────────────────────────────────

/// Describes a cross-profile transfer request coming from CLI or GUI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossProfileTransferRequest {
    pub source_profile: String,
    pub dest_profile: String,
    pub source_path: String,
    pub dest_path: String,
    pub recursive: bool,
    pub dry_run: bool,
    pub skip_existing: bool,
}

/// A single entry in the transfer plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossProfileTransferEntry {
    pub source_path: String,
    pub dest_path: String,
    pub display_name: String,
    pub size: u64,
    pub modified: Option<String>,
    pub is_dir: bool,
}

/// The full transfer plan built before execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossProfileTransferPlan {
    pub source_profile: String,
    pub dest_profile: String,
    pub entries: Vec<CrossProfileTransferEntry>,
    #[serde(default)]
    pub directories: Vec<CrossProfileTransferEntry>,
    pub total_files: u64,
    pub total_bytes: u64,
}

/// Summary returned after executing a transfer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossProfileTransferResult {
    pub planned_files: u64,
    pub transferred_files: u64,
    pub skipped_files: u64,
    pub failed_files: u64,
    pub total_bytes: u64,
    pub duration_ms: u64,
}

/// One planned file that did not transfer. `source_path` and `dest_path` are
/// empty when the runner can only say that the tally does not add up.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrossProfileFileFailure {
    pub source_path: String,
    pub dest_path: String,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct CrossProfileCopyOptions {
    pub source_size: Option<u64>,
    pub download_segments: crate::transfer_settings::DownloadSegmentsRequest,
    pub cancel_token: CancellationToken,
    /// Create-only upload through `upload_if_absent`: an existing destination
    /// is reported as `ProviderError::AlreadyExists` and never overwritten.
    pub create_only: bool,
}

impl Default for CrossProfileCopyOptions {
    fn default() -> Self {
        Self {
            source_size: None,
            download_segments: crate::transfer_settings::DownloadSegmentsRequest::Single {
                reason: "standalone copy has no source-size hint for segmented download"
                    .to_string(),
            },
            cancel_token: CancellationToken::new(),
            create_only: false,
        }
    }
}

// ── Core: single-file copy ─────────────────────────────────────────────────

/// Outcome of a copy, distinguishing a create-only skip from a written file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyFileOutcome {
    Copied,
    /// Only a `ProviderError::AlreadyExists` from `upload_if_absent` maps here.
    SkippedExisting,
}

/// Copy a single file from `source` to `dest` using a local temp-file bridge.
///
/// Flow: source.download() -> temp file -> dest.upload()
///
/// The temp file is in a folder no other user can enter, removed on drop.
/// Parent directories on the destination are created if missing.
///
/// When `dest` is an SFTP provider with key-based auth and a remote rsync
/// helper, the upload step is replaced by AeroRsync delta transfer: only
/// the bytes that differ from any pre-existing file at `dest_path` go on the
/// wire. Hard errors (host-key mismatch, protocol invariant violation) are
/// propagated unchanged; soft fallbacks ("file too small", "no key on disk")
/// transparently route back to the classic upload.
pub async fn copy_one_file(
    source: &mut dyn StorageProvider,
    dest: &mut dyn StorageProvider,
    source_path: &str,
    dest_path: &str,
    source_modified: Option<&str>,
) -> Result<(), ProviderError> {
    copy_one_file_with_options(
        source,
        dest,
        source_path,
        dest_path,
        source_modified,
        CrossProfileCopyOptions::default(),
    )
    .await
    .map(|_| ())
}

/// Copy a single file with transfer-phase options used by the GUI DAG path.
///
/// Keeps the same temp-file bridge and delta upload behavior as
/// [`copy_one_file`], while allowing the source download leg to opt into the
/// shared segmented helper when the provider honestly supports it.
/// With `options.create_only`, `Ok(CopyFileOutcome::SkippedExisting)` is
/// returned only for `AlreadyExists` from `upload_if_absent`; every source or
/// preparation error (including `AlreadyExists`) propagates as `Err`.
pub async fn copy_one_file_with_options(
    source: &mut dyn StorageProvider,
    dest: &mut dyn StorageProvider,
    source_path: &str,
    dest_path: &str,
    source_modified: Option<&str>,
    options: CrossProfileCopyOptions,
) -> Result<CopyFileOutcome, ProviderError> {
    // Dropped at the end of the copy, however it ends.
    let staging = crate::util::scratch::PrivateTemp::new("object")
        .map_err(|e| ProviderError::TransferFailed(format!("temp folder creation failed: {e}")))?;
    let tmp = staging.path();
    let tmp_path = tmp.to_string_lossy().to_string();

    download_source_to_temp(source, source_path, &tmp_path, &options).await?;

    preserve_temp_mtime(tmp, source_modified);

    // Ensure every ancestor exists. One mkdir of the immediate parent fails
    // when that parent is itself missing (SFTP, FTPS, Filen, Koofr).
    check_copy_cancel(&options.cancel_token)?;
    ensure_parent_dir(dest, dest_path, &options.cancel_token).await?;

    // Create-only copies must never fall back to delta or overwriting upload.
    if options.create_only {
        check_copy_cancel(&options.cancel_token)?;
        if !dest.supports_upload_if_absent() {
            return Err(ProviderError::NotSupported(
                "Provider cannot guarantee a create-only upload".into(),
            ));
        }
        return match dest.upload_if_absent(&tmp_path, dest_path, None).await {
            Ok(()) => confirm_destination_has_file(dest, dest_path)
                .await
                .map(|()| CopyFileOutcome::Copied),
            Err(ProviderError::AlreadyExists(_)) => Ok(CopyFileOutcome::SkippedExisting),
            Err(err) => Err(err),
        };
    }

    // Try delta transfer first (SFTP-only today). Returns None for non-SFTP
    // destinations or when downcast/probe declines: in both cases we proceed
    // to the classic upload below.
    check_copy_cancel(&options.cancel_token)?;
    if let Some(result) = try_delta_transfer(dest, SyncDirection::Upload, tmp, dest_path).await {
        if result.used_delta {
            // Delta path completed the transfer; confirm the file is there.
            return confirm_destination_has_file(dest, dest_path)
                .await
                .map(|()| CopyFileOutcome::Copied);
        }
        if let Some(err) = result.hard_error {
            // Hard error must surface: never silently retry the classic path
            // when the delta layer rejected for a security/protocol reason.
            return Err(delta_refusal(&err));
        }
        // fallback_reason set: declined gracefully, fall through to classic.
    }

    // Classic upload: from temp file to destination
    check_copy_cancel(&options.cancel_token)?;
    dest.upload(&tmp_path, dest_path, None).await?;
    confirm_destination_has_file(dest, dest_path)
        .await
        .map(|()| CopyFileOutcome::Copied)
}

/// The error of a delta upload that must not go on as a whole one. When the
/// server may already have the file it stays an unconfirmed one
/// ([`crate::providers::was_applied`]), which nothing sends again: with words
/// in front of the marker a retry copied the file once more.
pub(crate) fn delta_refusal(err: &str) -> ProviderError {
    let bare = err.strip_prefix("Transfer failed: ").unwrap_or(err);
    if bare.starts_with(crate::providers::APPLIED_UNCONFIRMED) {
        return ProviderError::TransferFailed(bare.to_string());
    }
    ProviderError::TransferFailed(format!("delta transfer rejected: {err}"))
}

/// Refuse to start a new destination operation after Stop.
fn check_copy_cancel(cancel: &CancellationToken) -> Result<(), ProviderError> {
    if cancel.is_cancelled() {
        Err(ProviderError::TransferFailed(
            "Transfer cancelled by user".to_string(),
        ))
    } else {
        Ok(())
    }
}

async fn download_source_to_temp(
    source: &mut dyn StorageProvider,
    source_path: &str,
    tmp_path: &str,
    options: &CrossProfileCopyOptions,
) -> Result<(), ProviderError> {
    if options.cancel_token.is_cancelled() {
        return Err(ProviderError::TransferFailed(
            "Transfer cancelled by user".to_string(),
        ));
    }

    let resolved = crate::transfer_settings::resolve_download_segments(
        &options.download_segments,
        Some(crate::transfer_settings::download_segments_preference_for(
            source.provider_type(),
        )),
    );
    tracing::info!(
        "cross-profile source download streams requested: {}",
        resolved
    );
    if resolved.count() > 1 {
        if let Some(source_size) = options.source_size {
            if let Some(segments) =
                crate::provider_transfer_executor::provider_segmented_download_eligible(
                    source,
                    source_size,
                    resolved.count(),
                    resolved.count() as usize,
                    crate::provider_transfer_executor::SegmentCutoff::Default,
                )
            {
                tracing::info!(
                    "cross-profile: segmented source download (remote={}, bytes={}, segments={})",
                    source_path,
                    source_size,
                    segments
                );
                match crate::provider_transfer_executor::run_provider_segmented_download(
                    source,
                    source_path,
                    tmp_path,
                    source_size,
                    segments,
                    None,
                    options.cancel_token.clone(),
                )
                .await
                {
                    // This is a staging file, not the destination commit: Stop
                    // must still prevent the subsequent upload.
                    Ok(()) if options.cancel_token.is_cancelled() => {
                        return Err(ProviderError::TransferFailed(
                            "Transfer cancelled by user".to_string(),
                        ));
                    }
                    Ok(()) => return Ok(()),
                    Err(err) if err.is_cancelled() => {
                        return Err(ProviderError::TransferFailed(err.to_string()));
                    }
                    Err(err) => {
                        err.report_fallback();
                        tracing::warn!(
                            "cross-profile: segmented source download failed, falling back to single-stream (remote={}, error={})",
                            source_path,
                            err
                        );
                    }
                }
            }
        }
    }

    check_copy_cancel(&options.cancel_token)?;
    source
        .download_checked(source_path, tmp_path, None, None)
        .await
}

// ── Planning: collect + filter + plan ──────────────────────────────────────

/// Recursively collect source entries using BFS, respecting depth and entry limits.
///
/// If `recursive` is false and the path is a directory, returns an error.
/// If `recursive` is true, performs a bounded BFS scan.
/// If the path is a file, returns a single entry.
///
/// The scan lists a folder only when [`WalkScope`] allows it, and plans each
/// file once ([`collect_tree`]): it used to queue every folder at the path its
/// listing gave, so a folder listed inside itself or as `/` planned the same
/// files again, or the account root's, and a folder outside the source was
/// copied as part of it.
pub async fn collect_source_entries(
    source: &mut dyn StorageProvider,
    root: &str,
    recursive: bool,
) -> Result<Vec<CrossProfileTransferEntry>, ProviderError> {
    Ok(collect_source_tree(source, root, recursive)
        .await?
        .into_iter()
        .filter(|entry| !entry.is_dir)
        .collect())
}

async fn collect_source_tree(
    source: &mut dyn StorageProvider,
    root: &str,
    recursive: bool,
) -> Result<Vec<CrossProfileTransferEntry>, ProviderError> {
    if is_virtual_root_path(root) {
        return collect_virtual_root_entries(source, root, recursive).await;
    }

    // Check if root is a file (stat it). A prefix-only directory stats as
    // missing and is recovered from its listing.
    let root_stat = stat_for_plan(source, root).await?;

    if !root_stat.is_dir {
        // Single file
        return Ok(vec![CrossProfileTransferEntry {
            source_path: root.to_string(),
            dest_path: String::new(), // filled by plan_transfer
            display_name: fallback_display_name(&root_stat.name, &root_stat.path),
            size: root_stat.size,
            modified: root_stat.modified.clone(),
            is_dir: false,
        }]);
    }

    // It's a directory: recursive must be true
    if !recursive {
        return Err(ProviderError::InvalidPath(format!(
            "'{}' is a directory; use --recursive to transfer directories",
            root
        )));
    }

    collect_tree(source, &root_stat.path).await
}

async fn collect_virtual_root_entries(
    source: &mut dyn StorageProvider,
    root: &str,
    recursive: bool,
) -> Result<Vec<CrossProfileTransferEntry>, ProviderError> {
    if !recursive {
        return Err(ProviderError::InvalidPath(format!(
            "'{}' is a directory; use --recursive to transfer directories",
            root
        )));
    }

    collect_tree(source, root).await
}

/// The files under the folder `root`, for a recursive copy: a bounded
/// depth-first walk shared by a folder and the virtual root. Each folder is
/// listed only when [`WalkScope`] allows it (strictly under `root`, not the
/// folder listed or above it, not listed already), the root's spelling
/// learned from its own listing, and each file is planned once. Symlinked
/// directories are omitted without descent or destination directory creation.
/// A real folder refused by the walk fails the plan: silently skipping it
/// would report an incomplete copy as successful.
async fn collect_tree(
    source: &mut dyn StorageProvider,
    root: &str,
) -> Result<Vec<CrossProfileTransferEntry>, ProviderError> {
    let mut entries = Vec::new();
    let mut scope = WalkScope::new(root);
    let mut planned = std::collections::HashSet::new();
    let mut queue: Vec<(String, usize)> = vec![(root.to_string(), 0)];

    while let Some((dir, depth)) = queue.pop() {
        if depth >= MAX_SCAN_DEPTH {
            return Err(ProviderError::TransferFailed(format!(
                "cannot plan the complete tree: depth limit reached at {dir}"
            )));
        }
        // An unreadable folder is not an empty folder and cannot produce a
        // successful partial plan.
        let listing = source.list(&dir).await?;
        if depth == 0 {
            scope.learn_root_listing(&listing);
        }

        for e in listing {
            if entries.len() >= MAX_SCAN_ENTRIES {
                return Err(ProviderError::TransferFailed(
                    "cannot plan the complete tree: entry limit reached".into(),
                ));
            }
            let follows = e.is_walkable_dir();
            match scope.place(&dir, &e.path, follows) {
                WalkStep::Follow => {}
                WalkStep::AlreadyListed => continue,
                step => {
                    return Err(ProviderError::ServerError(refused_transfer(
                        root, &dir, &e.path, step,
                    )))
                }
            }
            if e.is_dir && e.is_symlink {
                continue;
            }
            if follows {
                queue.push((e.path.clone(), depth + 1));
            }
            if planned.insert(walk_path_key(&e.path)) {
                let display_name = fallback_display_name(&e.name, &e.path);
                entries.push(CrossProfileTransferEntry {
                    source_path: e.path,
                    dest_path: String::new(), // filled by plan_transfer
                    display_name,
                    size: e.size,
                    modified: e.modified,
                    is_dir: e.is_dir,
                });
            }
        }
    }

    Ok(entries)
}

/// Check whether a file should be skipped because it already exists on the
/// destination with matching size and a time not older than the source,
/// within the shared modification window. This is the one-way sync rule:
/// an upload-time-only backend must not copy the same bytes on every run.
/// Missing or incomparable times fall back to size, as in one-way sync.
///
/// Returns `Ok(true)` to skip, `Ok(false)` to transfer, or propagates errors
/// (except NotFound, which means "not present → transfer"). Callers must fail
/// the file on `Err` instead of copying over a destination they could not check.
pub async fn should_skip_existing(
    source_precision: Option<std::time::Duration>,
    dest: &mut dyn StorageProvider,
    dest_path: &str,
    source_entry: &CrossProfileTransferEntry,
) -> Result<bool, ProviderError> {
    match dest.stat(dest_path).await {
        Ok(existing) => {
            let window = crate::sync_core::mtime::ModifyWindow::resolve(
                None,
                source_precision,
                dest.mtime_precision(),
                crate::sync_core::mtime::SizeOnlyReason::for_provider(dest.provider_type()),
            );
            Ok(!existing.is_dir
                && !existing.is_symlink
                && existing.size == source_entry.size
                && !matches!(
                    window.order_text(
                        source_entry.modified.as_deref(),
                        existing.modified.as_deref()
                    ),
                    Some(std::cmp::Ordering::Greater)
                ))
        }
        Err(ProviderError::NotFound(_)) => Ok(false),
        Err(err) => Err(err),
    }
}

/// User-facing reason for a failed skip-existing destination probe. Every
/// cross-profile caller reports this failure verbatim rather than copying
/// over a destination file whose existence it could not verify.
pub fn skip_existing_probe_message(dest_path: &str, err: &ProviderError) -> String {
    format!("skip-existing check failed for {dest_path}: {err}")
}

/// What to do for one file when `skip_existing` is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipExistingDecision {
    /// Matching destination file found: skip without copying.
    Skip,
    /// Destination absent or different: copy with ordinary `upload`.
    Copy,
    /// `stat` returned `NotSupported` (such as ImageKit listings that can omit
    /// files) and the backend offers create-only `upload_if_absent`: upload
    /// create-only and treat `AlreadyExists` as a skip.
    CreateOnly,
}

/// Resolve `skip_existing` for a file. Probe errors stay fail-closed except
/// `NotFound` (`Copy`) and `NotSupported` on backends with
/// `supports_upload_if_absent()` (`CreateOnly`). Every other `stat` error is
/// returned unchanged and must fail the file rather than copy it.
pub async fn skip_existing_decision(
    source_precision: Option<std::time::Duration>,
    dest: &mut dyn StorageProvider,
    dest_path: &str,
    source_entry: &CrossProfileTransferEntry,
) -> Result<SkipExistingDecision, ProviderError> {
    match should_skip_existing(source_precision, dest, dest_path, source_entry).await {
        Ok(true) => Ok(SkipExistingDecision::Skip),
        Ok(false) => Ok(SkipExistingDecision::Copy),
        Err(ProviderError::NotSupported(_)) if dest.supports_upload_if_absent() => {
            Ok(SkipExistingDecision::CreateOnly)
        }
        Err(err) => Err(err),
    }
}

/// Create-only copy for a `CreateOnly` skip-existing decision. Calls
/// `upload_if_absent` (never `upload`) and returns its typed
/// [`CopyFileOutcome`]. Source `AlreadyExists` and other download/preparation
/// failures are returned as `Err`, never as `SkippedExisting`.
pub async fn copy_one_file_if_absent(
    source: &mut dyn StorageProvider,
    dest: &mut dyn StorageProvider,
    entry: &CrossProfileTransferEntry,
) -> Result<CopyFileOutcome, ProviderError> {
    let options = CrossProfileCopyOptions {
        create_only: true,
        ..Default::default()
    };
    copy_one_file_with_options(
        source,
        dest,
        &entry.source_path,
        &entry.dest_path,
        entry.modified.as_deref(),
        options,
    )
    .await
}

/// The titles of this Immich account that a path does not name exactly: one
/// that several albums have, and one with a slash in it, which reads as a file
/// in another album. A copy would take one album for the other, or leave one
/// out, and report success. Empty for every other provider.
pub async fn shared_album_titles(
    provider: &mut dyn StorageProvider,
) -> Result<std::collections::HashSet<String>, ProviderError> {
    if provider.provider_type() != crate::providers::ProviderType::Immich {
        return Ok(Default::default());
    }
    let mut seen = std::collections::HashSet::new();
    let albums = provider.list("/").await?;
    Ok(albums
        .into_iter()
        .filter(|album| {
            album.is_dir && (album.name.contains('/') || !seen.insert(album.name.clone()))
        })
        .map(|album| album.name)
        .collect())
}

/// Refuses a copy one of whose `paths` names one of the `shared` albums.
pub fn refuse_a_shared_album<'a>(
    shared: &std::collections::HashSet<String>,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<(), ProviderError> {
    if shared.is_empty() {
        return Ok(());
    }
    for path in paths {
        let key = path.trim_matches('/');
        for title in shared.iter().filter(|t| t.contains('/')) {
            let ambiguous = title.trim_matches('/');
            if path == title
                || key == ambiguous
                || key
                    .strip_prefix(ambiguous)
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                return Err(ProviderError::InvalidPath(format!(
                    "The album '{title}' contains a slash. Rename it in Immich and copy again."
                )));
            }
        }
        let title = key.split('/').next().unwrap_or_default();
        if shared.contains(title) {
            return Err(ProviderError::InvalidPath(format!(
                "There is more than one album called '{title}', so the copy cannot tell them apart. Rename one in Immich and copy again."
            )));
        }
    }
    Ok(())
}

/// Build a transfer plan by collecting source entries and computing destination paths.
///
/// This function does NOT execute any transfer and does NOT filter skip-existing
/// (filtering happens at execution time so the caller can track skip counts).
/// The full plan is always returned, suitable for both dry-run display and execution.
pub async fn plan_transfer(
    source: &mut dyn StorageProvider,
    dest: &mut dyn StorageProvider,
    request: &CrossProfileTransferRequest,
) -> Result<CrossProfileTransferPlan, ProviderError> {
    let source_path = resolved_source_path(source, &request.source_path).await?;
    let shared_albums = shared_album_titles(source).await?;
    if is_virtual_root_path(&source_path) || source_path.trim_matches('/').is_empty() {
        refuse_a_shared_album(&shared_albums, shared_albums.iter().map(String::as_str))?;
    }
    refuse_a_shared_album(&shared_albums, [source_path.as_str()])?;
    let root_stat = effective_root_stat(source, &source_path).await?;

    // 1. Collect source entries
    let collected = collect_source_tree(source, &source_path, request.recursive).await?;
    let (mut directories, mut entries): (Vec<_>, Vec<_>) =
        collected.into_iter().partition(|entry| entry.is_dir);

    // 2. Compute destination paths
    if !root_stat.is_dir {
        // Single file: dest_path is the request's dest_path directly
        entries[0].dest_path = request.dest_path.clone();
    } else {
        // Recursive: strip source root and append to dest_path.
        // Some providers return canonical paths that differ from the caller input,
        // so we accept both the request path and the provider-reported root path.
        let source_roots = source_root_candidates(&source_path, &root_stat.path);
        // The relative part comes from the source server's listing. A name
        // with a `..` or `.` segment would be appended to the destination
        // as is and land outside it, while the scope check normalizes the
        // path and passes it (deep-scan 35). Such a plan is refused before
        // anything is sent.
        if let Some(escaping) = entries
            .iter()
            .chain(directories.iter())
            .find(|entry| relative_leaves_the_root(&source_roots, &entry.source_path))
        {
            return Err(ProviderError::InvalidPath(format!(
                "Refusing the transfer: the source lists '{}', whose path leaves the folder being copied",
                escaping.source_path
            )));
        }
        for entry in &mut entries {
            entry.dest_path = map_dest_path(&source_roots, &entry.source_path, &request.dest_path);
        }
        for directory in &mut directories {
            directory.dest_path =
                map_dest_path(&source_roots, &directory.source_path, &request.dest_path);
        }
        // Even an entirely empty source needs its destination root.
        directories.insert(
            0,
            CrossProfileTransferEntry {
                source_path: source_path.clone(),
                dest_path: request.dest_path.clone(),
                display_name: fallback_display_name(&root_stat.name, &root_stat.path),
                size: 0,
                modified: root_stat.modified.clone(),
                is_dir: true,
            },
        );
    }

    // Before the first folder is made there: an album chosen for its title
    // could be the shared one.
    let shared_albums = shared_album_titles(dest).await?;
    let planned = entries.iter().chain(directories.iter());
    refuse_a_shared_album(&shared_albums, planned.map(|e| e.dest_path.as_str()))?;

    if plan_includes_raw_crypt_marker(&entries) {
        return Err(ProviderError::InvalidConfig(
            "overlay not applied: the source plan contains the AeroCrypt marker .aerocrypt.tsv, so this transfer would copy ciphertext. Connect the source through its crypt overlay.".into(),
        ));
    }

    let total_files = entries.len() as u64;
    let total_bytes = entries.iter().map(|e| e.size).sum();

    Ok(CrossProfileTransferPlan {
        source_profile: request.source_profile.clone(),
        dest_profile: request.dest_profile.clone(),
        entries,
        directories,
        total_files,
        total_bytes,
    })
}

// ── Helpers ────────────────────────────────────────────────────────────────

/// Materialize the directory part of an approved plan before copying files.
/// Any failed mkdir aborts execution, including a tree containing only empty
/// directories. Cancellation is checked before each remote mutation.
pub async fn ensure_planned_directories(
    dest: &mut dyn StorageProvider,
    directories: &[CrossProfileTransferEntry],
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<(), ProviderError> {
    let check_cancel = || {
        if cancelled() {
            Err(ProviderError::TransferFailed(
                "Transfer cancelled by user".into(),
            ))
        } else {
            Ok(())
        }
    };
    // Precreating encrypted folders would bypass upload's phantom-parent
    // guard. Check the entire directory plan before creating any of it.
    if let Some(overlay) = dest
        .as_any_mut()
        .downcast_mut::<crate::crypt_overlay_provider::CryptOverlayProvider>()
    {
        let mut checked = std::collections::HashSet::new();
        for directory in directories {
            check_cancel()?;
            overlay
                .check_directory_creation(&directory.dest_path, &mut checked)
                .await?;
        }
    }
    let mut created = std::collections::HashSet::new();
    for directory in directories {
        for ancestor in crate::community_benchmark::benchmark_mkdir_ladder(&directory.dest_path) {
            check_cancel()?;
            if !created.insert(ancestor.clone()) {
                continue;
            }
            match dest.mkdir(&ancestor).await {
                Ok(()) => {}
                // Existing ancestors can return generic or permission errors
                // on mkdir. Only a successful stat proving a directory permits
                // execution to continue; preserve the mkdir failure otherwise.
                Err(error) => match dest.stat(&ancestor).await {
                    Ok(entry) if entry.is_dir => {}
                    Ok(_) => return Err(ProviderError::AlreadyExists(ancestor)),
                    Err(_) => {
                        return Err(ProviderError::TransferFailed(format!(
                            "cannot create destination directory {ancestor}: {error}"
                        )))
                    }
                },
            }
        }
    }
    check_cancel()
}

/// Create every missing ancestor of `dest_path` (mkdir -p).
///
/// A single mkdir of the immediate parent fails on path-rooted protocols
/// when that parent is itself missing (`nested/deep/deeper/tiny.txt` needs
/// `nested` and `nested/deep` first). `AlreadyExists` is success. Any other
/// mkdir error is ignored here: an existing folder often answers with a
/// protocol code that is not `AlreadyExists`, and the upload that follows
/// is what reports a parent that is really missing.
async fn ensure_parent_dir(
    dest: &mut dyn StorageProvider,
    dest_path: &str,
    cancel: &CancellationToken,
) -> Result<(), ProviderError> {
    check_copy_cancel(cancel)?;
    // The overlay's upload owns parent creation and its plaintext-folder
    // refusal. Precreating through mkdir would bypass that refusal by making
    // a parallel encrypted tree before upload can inspect the missing parent.
    if dest
        .as_any_mut()
        .is::<crate::crypt_overlay_provider::CryptOverlayProvider>()
    {
        return Ok(());
    }
    let Some(parent) = remote_parent_dir(dest_path) else {
        return Ok(());
    };
    for ancestor in crate::community_benchmark::benchmark_mkdir_ladder(&parent) {
        check_copy_cancel(cancel)?;
        match dest.mkdir(&ancestor).await {
            Ok(()) | Err(ProviderError::AlreadyExists(_)) => {}
            Err(err) => {
                tracing::debug!("cross-profile: mkdir {}: {}", ancestor, err);
            }
        }
    }
    check_copy_cancel(cancel)
}

/// The folder a remote file lives in, split on `/` so a Windows host does
/// not rewrite the remote path. `None` when the file sits at the root.
fn remote_parent_dir(dest_path: &str) -> Option<String> {
    let trimmed = dest_path.trim_end_matches('/');
    let (parent, _) = trimmed.rsplit_once('/')?;
    if parent.trim_start_matches('/').is_empty() {
        None
    } else {
        Some(parent.to_string())
    }
}

/// After an upload that returned success, the destination must actually
/// hold the file. A provider that answers OK and then drops the object
/// (or renames it away from `dest_path`) used to be counted as transferred.
/// A stat that fails for any reason other than `NotFound` is not proof the
/// file is missing, so the upload result stands.
async fn confirm_destination_has_file(
    dest: &mut dyn StorageProvider,
    dest_path: &str,
) -> Result<(), ProviderError> {
    match dest.stat(dest_path).await {
        Ok(_) => Ok(()),
        Err(ProviderError::NotFound(_)) => Err(ProviderError::TransferFailed(format!(
            "upload reported success but {dest_path} is not on the destination"
        ))),
        Err(err) => {
            tracing::debug!(
                "cross-profile: destination stat after upload failed ({}); keeping the upload result",
                err
            );
            Ok(())
        }
    }
}

/// `stat` of an object-store prefix is `NotFound` when the folder is only a
/// common prefix (S3 HEAD of a key that was never a marker). Listing that
/// prefix is how `ls` sees it. An empty listing is not proof: a missing
/// prefix lists as empty too, and stays `NotFound`.
async fn stat_for_plan(
    source: &mut dyn StorageProvider,
    path: &str,
) -> Result<crate::providers::types::RemoteEntry, ProviderError> {
    match source.stat(path).await {
        Ok(entry) => Ok(entry),
        Err(ProviderError::NotFound(missing)) => match source.list(path).await {
            Ok(listing) if !listing.is_empty() => {
                let name = path
                    .rsplit('/')
                    .find(|segment| !segment.is_empty())
                    .unwrap_or(path)
                    .to_string();
                Ok(crate::providers::types::RemoteEntry::directory(
                    name,
                    path.to_string(),
                ))
            }
            _ => Err(ProviderError::NotFound(missing)),
        },
        Err(err) => Err(err),
    }
}

/// Planned files with no transferred, skipped, or failed outcome. The runner
/// adds this gap to `failed` so a result can be reconciled:
/// `transferred + skipped + failed == planned`.
pub fn transfer_tally_gap(planned: u64, transferred: u64, skipped: u64, failed: u64) -> u64 {
    let accounted = transferred.saturating_add(skipped).saturating_add(failed);
    planned.saturating_sub(accounted)
}

/// Named file failures already counted in `failed`, plus one unnamed row when
/// `gap` files never received an outcome. A zero gap leaves the list as it is,
/// so a file that already has a row is not recorded twice.
pub fn failures_with_tally_gap(
    mut failures: Vec<CrossProfileFileFailure>,
    gap: u64,
) -> Vec<CrossProfileFileFailure> {
    if gap > 0 {
        failures.push(CrossProfileFileFailure {
            source_path: String::new(),
            dest_path: String::new(),
            error: format!("{gap} planned file(s) left the run without a result"),
        });
    }
    failures
}

/// A headed AeroCrypt source that was read raw puts `.aerocrypt.tsv` in the
/// plan. Copying that plan writes ciphertext and reports success.
pub fn plan_includes_raw_crypt_marker(entries: &[CrossProfileTransferEntry]) -> bool {
    entries.iter().any(|entry| {
        entry.display_name == ".aerocrypt.tsv"
            || entry.source_path == ".aerocrypt.tsv"
            || entry.source_path.ends_with("/.aerocrypt.tsv")
    })
}

/// Ensure a directory path ends with '/'.
fn normalize_dir(path: &str) -> String {
    if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{}/", path)
    }
}

/// The provider's root as a plan names it. A path of spaces is a folder of
/// that name, not the root.
fn is_virtual_root_path(path: &str) -> bool {
    path.is_empty() || path == "/" || path == "."
}

/// The name a plan shows for an entry: its own, as given, or the last
/// segment of its path when it has none.
fn fallback_display_name(name: &str, path: &str) -> String {
    if !name.is_empty() {
        return name.to_string();
    }

    Path::new(path)
        .file_name()
        .map(|segment| segment.to_string_lossy().to_string())
        .filter(|segment| !segment.is_empty())
        .unwrap_or_else(|| path.trim_matches('/').to_string())
}

async fn resolved_source_path(
    source: &mut dyn StorageProvider,
    requested_path: &str,
) -> Result<String, ProviderError> {
    // A Swift account opened in its start folder still has its root at `/`.
    if requested_path == "/" && source.provider_type() == crate::providers::ProviderType::Swift {
        return Ok(requested_path.to_string());
    }
    if is_virtual_root_path(requested_path) {
        source.pwd().await
    } else {
        Ok(requested_path.to_string())
    }
}

async fn effective_root_stat(
    source: &mut dyn StorageProvider,
    source_path: &str,
) -> Result<crate::providers::types::RemoteEntry, ProviderError> {
    if is_virtual_root_path(source_path) {
        return Ok(crate::providers::types::RemoteEntry {
            name: "/".to_string(),
            path: source_path.to_string(),
            is_dir: true,
            size: 0,
            modified: None,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: std::collections::HashMap::new(),
        });
    }

    let stat = stat_for_plan(source, source_path).await?;
    if stat.name.is_empty() && is_virtual_root_path(&stat.path) {
        Ok(crate::providers::types::RemoteEntry {
            name: "/".to_string(),
            path: source_path.to_string(),
            is_dir: true,
            size: 0,
            modified: None,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: std::collections::HashMap::new(),
        })
    } else {
        Ok(stat)
    }
}

fn preserve_temp_mtime(path: &Path, source_modified: Option<&str>) {
    let Some(source_modified) = source_modified else {
        return;
    };

    let Some(file_time) =
        crate::parse_remote_mtime(source_modified).map(|secs| FileTime::from_unix_time(secs, 0))
    else {
        tracing::debug!(
            "cross-profile: unsupported mtime format '{}'",
            source_modified
        );
        return;
    };

    if let Err(err) = filetime::set_file_mtime(path, file_time) {
        tracing::debug!("cross-profile: failed to preserve temp-file mtime: {}", err);
    }
}

/// Whether the part of `source_file` below its root has a segment that moves
/// out of it (`..`) or is not a name (`.`). Segments are split on `/` and on
/// `\`, which some destinations take for a separator.
fn relative_leaves_the_root(source_roots: &[String], source_file: &str) -> bool {
    let relative = source_roots
        .iter()
        .find_map(|root| source_file.strip_prefix(root))
        .unwrap_or(source_file);
    relative
        .split(['/', '\\'])
        .any(|segment| segment == ".." || segment == ".")
}

/// Map a source file path to its corresponding destination path.
///
/// For single files: dest_path is used directly.
/// For recursive: strips the source root prefix and appends to dest_path.
fn map_dest_path(source_roots: &[String], source_file: &str, dest_base: &str) -> String {
    let relative = source_roots
        .iter()
        .find_map(|root| source_file.strip_prefix(root))
        .unwrap_or(source_file)
        .trim_start_matches('/');

    if relative.is_empty() {
        // Single file case: source_file == source_root (without trailing /)
        dest_base.to_string()
    } else {
        let dest_base = if dest_base.ends_with('/') {
            dest_base.to_string()
        } else {
            format!("{}/", dest_base)
        };
        format!("{}{}", dest_base, relative)
    }
}

fn source_root_candidates(request_path: &str, provider_root: &str) -> Vec<String> {
    let mut roots = vec![normalize_dir(request_path)];
    let provider_root = normalize_dir(provider_root);
    if !roots.iter().any(|root| root == &provider_root) {
        roots.push(provider_root);
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name keeps its spaces in a plan: ` a` was shown as `a`, a path of
    /// spaces was taken for the provider's root, and ` .aerocrypt.tsv`, a
    /// file of its own, for the vault marker.
    #[test]
    fn a_plan_keeps_the_spaces_of_a_name() {
        assert_eq!(super::fallback_display_name(" a ", "/x/ a "), " a ");
        assert_eq!(super::fallback_display_name("", "/x/  "), "  ");
        assert!(!super::is_virtual_root_path("   "));
        assert!(super::is_virtual_root_path("/") && super::is_virtual_root_path(""));
        let entry = |display: &str, source: &str| super::CrossProfileTransferEntry {
            source_path: source.into(),
            dest_path: String::new(),
            display_name: display.into(),
            size: 0,
            modified: None,
            is_dir: false,
        };
        assert!(!super::plan_includes_raw_crypt_marker(&[entry(
            " .aerocrypt.tsv",
            "/v/ .aerocrypt.tsv"
        )]));
        assert!(super::plan_includes_raw_crypt_marker(&[entry(
            ".aerocrypt.tsv",
            "/v/.aerocrypt.tsv"
        )]));
    }

    /// Two albums called Trip, one empty, and a Home: the copy that would touch
    /// a Trip, on either side, ends before anything is made.
    #[tokio::test]
    async fn a_copy_never_takes_one_album_for_another() {
        use crate::providers::immich::{ImmichConfig, ImmichProvider};
        use crate::providers::RemoteEntry;
        use crate::sync_core::scan::tests::WalkTreeProvider;
        use std::collections::HashMap;
        for order in [["t1", "t2"], ["t2", "t1"]] {
            let albums = serde_json::json!([
                {"id": order[0], "albumName": "Trip", "assetCount": 0},
                {"id": "h", "albumName": "Home", "assetCount": 0},
                {"id": order[1], "albumName": "Trip", "assetCount": 1},
            ])
            .to_string();
            let searches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let searched = searches.clone();
            let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
                if uri.path() == "/api/search/metadata" {
                    searched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let albums = albums.clone();
                async move {
                    match uri.path() {
                        "/api/server/ping" => r#"{"res":"pong"}"#.to_string(),
                        "/api/server/version" => r#"{"major":3,"minor":2,"patch":2}"#.to_string(),
                        "/api/users/me" => r#"{"id":"u","email":"u@example.test"}"#.to_string(),
                        "/api/albums" => albums,
                        "/api/search/metadata" => {
                            r#"{"assets":{"items":[],"nextPage":null}}"#.to_string()
                        }
                        path => serde_json::json!({"id": path.rsplit('/').next(),
                            "albumName": "x", "assetCount": 0})
                        .to_string(),
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut photos = ImmichProvider::new(ImmichConfig::new(&origin, "key"));
            photos.connect().await.unwrap();
            let mut files = WalkTreeProvider::new(
                HashMap::from([(
                    "/src".to_string(),
                    vec![RemoteEntry::file("a.jpg".into(), "/src/a.jpg".into(), 1)],
                )]),
                false,
            );
            let request = |source: &str, dest: &str| CrossProfileTransferRequest {
                source_profile: "s".into(),
                dest_profile: "d".into(),
                source_path: source.into(),
                dest_path: dest.into(),
                recursive: true,
                dry_run: false,
                skip_existing: false,
            };
            for source in ["/Trip", "/Trip/a.jpg", "/", "//", ".", "Trip"] {
                let error = plan_transfer(&mut photos, &mut files, &request(source, "/out"))
                    .await
                    .unwrap_err();
                assert!(
                    error.to_string().contains("called 'Trip'"),
                    "{source}: {error}"
                );
            }
            // Refused on the titles, before any album is walked.
            assert_eq!(searches.load(std::sync::atomic::Ordering::SeqCst), 0);
            plan_transfer(&mut photos, &mut files, &request("/Home", "/out"))
                .await
                .unwrap();
            let error = plan_transfer(&mut files, &mut photos, &request("/src", "/Trip"))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("called 'Trip'"), "{error}");
            plan_transfer(&mut files, &mut photos, &request("/src", "/Home"))
                .await
                .unwrap();
            server.abort();
        }
    }

    #[tokio::test]
    async fn an_album_with_a_slash_is_not_taken_for_a_file_of_another() {
        use crate::providers::immich::{ImmichConfig, ImmichProvider};
        use crate::sync_core::scan::tests::WalkTreeProvider;
        use std::collections::HashMap;
        for copies in [1, 2] {
            let mut albums = vec![serde_json::json!({"id":"t","albumName":"Trip","assetCount":1})];
            for i in 0..copies {
                albums.push(
                    serde_json::json!({"id":i.to_string(),"albumName":"Trip/2026","assetCount":1}),
                );
            }
            let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
                let albums = albums.clone();
                async move {
                    if uri.path() == "/api/albums" {
                        serde_json::json!(albums).to_string()
                    } else {
                        serde_json::json!({"assets":{"items":[{"id":"wrong","originalFileName":"2026","type":"IMAGE"}],"nextPage":null}}).to_string()
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut photos = ImmichProvider::new(ImmichConfig::new(&origin, "key"));
            let mut files = WalkTreeProvider::new(HashMap::new(), false);
            for path in ["/", "/Trip/2026"] {
                let request = CrossProfileTransferRequest {
                    source_profile: "s".into(),
                    dest_profile: "d".into(),
                    source_path: path.into(),
                    dest_path: "/out".into(),
                    recursive: true,
                    dry_run: true,
                    skip_existing: false,
                };
                let result = plan_transfer(&mut photos, &mut files, &request).await;
                assert!(matches!(result, Err(e) if e.to_string().contains("contains a slash")));
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn recursive_plan_never_walks_or_recreates_symlinked_directories() {
        use crate::providers::RemoteEntry;
        use crate::sync_core::scan::tests::WalkTreeProvider;
        use std::collections::HashMap;
        use std::sync::atomic::Ordering;

        for root in ["/src", "/"] {
            let prefix = root.trim_end_matches('/');
            let back_path = format!("{prefix}/back");
            let external_path = format!("{prefix}/external");
            let empty_path = format!("{prefix}/empty");
            let file_path = format!("{prefix}/data");
            let mut back = RemoteEntry::directory("back".into(), back_path.clone());
            back.is_symlink = true;
            back.link_target = Some("..".into());
            let mut external = RemoteEntry::directory("external".into(), external_path.clone());
            external.is_symlink = true;
            external.link_target = Some("/outside".into());
            let mut source = WalkTreeProvider::new(
                HashMap::from([
                    (
                        root.into(),
                        vec![
                            back,
                            external,
                            RemoteEntry::directory("empty".into(), empty_path.clone()),
                            RemoteEntry::file("data".into(), file_path.clone(), 7),
                        ],
                    ),
                    (empty_path, vec![]),
                ]),
                false,
            );
            // Either linked directory would fail if the planner listed it.
            source.unlistable.extend([back_path, external_path]);
            let mut dest = WalkTreeProvider::new(HashMap::new(), false);
            let request = CrossProfileTransferRequest {
                source_profile: "source".into(),
                dest_profile: "dest".into(),
                source_path: root.into(),
                dest_path: "/out".into(),
                recursive: true,
                dry_run: true,
                skip_existing: false,
            };
            let plan = plan_transfer(&mut source, &mut dest, &request)
                .await
                .unwrap();
            assert_eq!(plan.total_files, 1);
            assert_eq!(plan.total_bytes, 7);
            assert_eq!(plan.entries[0].source_path, file_path);
            assert_eq!(plan.entries[0].dest_path, "/out/data");
            assert_eq!(
                plan.directories
                    .iter()
                    .map(|e| e.dest_path.as_str())
                    .collect::<Vec<_>>(),
                ["/out", "/out/empty"]
            );
            assert_eq!(dest.writes.load(Ordering::Relaxed), 0);
            ensure_planned_directories(&mut dest, &plan.directories, || false)
                .await
                .unwrap();
            assert_eq!(
                dest.writes.load(Ordering::Relaxed),
                2,
                "only the destination root and genuine empty directory are created"
            );
        }
    }

    #[tokio::test]
    async fn recursive_plan_preserves_empty_root_and_nested_directories_without_writes() {
        use crate::providers::RemoteEntry;
        use crate::sync_core::scan::tests::WalkTreeProvider;
        use std::collections::HashMap;
        let request = CrossProfileTransferRequest {
            source_profile: "source".into(),
            dest_profile: "dest".into(),
            source_path: "/src".into(),
            dest_path: "/out".into(),
            recursive: true,
            dry_run: true,
            skip_existing: false,
        };
        let mut dest = WalkTreeProvider::new(HashMap::new(), false);
        let mut source = WalkTreeProvider::new(
            HashMap::from([
                (
                    "/src".into(),
                    vec![
                        RemoteEntry::directory("empty".into(), "/src/empty".into()),
                        RemoteEntry::file("data".into(), "/src/data".into(), 7),
                    ],
                ),
                (
                    "/src/empty".into(),
                    vec![RemoteEntry::directory(
                        "nested".into(),
                        "/src/empty/nested".into(),
                    )],
                ),
                ("/src/empty/nested".into(), vec![]),
            ]),
            false,
        );
        let plan = plan_transfer(&mut source, &mut dest, &request)
            .await
            .unwrap();
        assert_eq!(plan.total_files, 1);
        assert_eq!(plan.total_bytes, 7);
        assert_eq!(plan.entries[0].dest_path, "/out/data");
        assert_eq!(
            plan.directories
                .iter()
                .map(|entry| entry.dest_path.as_str())
                .collect::<Vec<_>>(),
            ["/out", "/out/empty", "/out/empty/nested"]
        );
        assert_eq!(dest.writes.load(std::sync::atomic::Ordering::Relaxed), 0);

        let mut empty = WalkTreeProvider::new(HashMap::from([("/src".into(), vec![])]), false);
        let plan = plan_transfer(&mut empty, &mut dest, &request)
            .await
            .unwrap();
        assert!(plan.entries.is_empty());
        assert_eq!(plan.directories.len(), 1);
        assert_eq!(plan.directories[0].dest_path, "/out");

        source.unlistable.insert("/src/empty".into());
        assert!(
            plan_transfer(&mut source, &mut dest, &request)
                .await
                .is_err(),
            "unreadable is not empty"
        );
    }

    #[test]
    fn request_serialization_roundtrip() {
        let req = CrossProfileTransferRequest {
            source_profile: "Source SFTP".into(),
            dest_profile: "Dest S3".into(),
            source_path: "/data/file.txt".into(),
            dest_path: "/backup/file.txt".into(),
            recursive: true,
            dry_run: false,
            skip_existing: true,
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: CrossProfileTransferRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.source_profile, "Source SFTP");
        assert!(back.recursive);
        assert!(back.skip_existing);
    }

    #[test]
    fn plan_empty_entries() {
        let plan = CrossProfileTransferPlan {
            source_profile: "A".into(),
            dest_profile: "B".into(),
            entries: vec![],
            directories: vec![],
            total_files: 0,
            total_bytes: 0,
        };
        assert_eq!(plan.entries.len(), 0);
        assert_eq!(plan.total_files, 0);
    }

    #[test]
    fn plan_with_entries() {
        let entry = CrossProfileTransferEntry {
            source_path: "/src/a.txt".into(),
            dest_path: "/dst/a.txt".into(),
            display_name: "a.txt".into(),
            size: 1024,
            modified: Some("2026-01-01T00:00:00Z".into()),
            is_dir: false,
        };
        let plan = CrossProfileTransferPlan {
            source_profile: "A".into(),
            dest_profile: "B".into(),
            entries: vec![entry.clone()],
            directories: vec![],
            total_files: 1,
            total_bytes: 1024,
        };
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].size, 1024);
        assert!(!plan.entries[0].is_dir);
    }

    #[test]
    fn result_defaults() {
        let res = CrossProfileTransferResult {
            planned_files: 10,
            transferred_files: 8,
            skipped_files: 1,
            failed_files: 1,
            total_bytes: 2048,
            duration_ms: 500,
        };
        assert_eq!(
            res.planned_files,
            res.transferred_files + res.skipped_files + res.failed_files
        );
    }

    // ── Phase 2 tests ──────────────────────────────────────────────────

    #[test]
    fn normalize_dir_adds_slash() {
        assert_eq!(normalize_dir("/data"), "/data/");
        assert_eq!(normalize_dir("/data/"), "/data/");
        assert_eq!(normalize_dir("/"), "/");
    }

    #[test]
    fn map_dest_path_root_file() {
        // File directly under source root
        assert_eq!(
            map_dest_path(&["/data/".to_string()], "/data/file.txt", "/backup/"),
            "/backup/file.txt"
        );
    }

    #[test]
    fn map_dest_path_recursive() {
        let source_roots = vec!["/data/".to_string()];
        assert_eq!(
            map_dest_path(&source_roots, "/data/a.txt", "/backup/"),
            "/backup/a.txt"
        );
        assert_eq!(
            map_dest_path(&source_roots, "/data/sub/b.txt", "/backup/"),
            "/backup/sub/b.txt"
        );
        assert_eq!(
            map_dest_path(&source_roots, "/data/sub/deep/c.txt", "/backup"),
            "/backup/sub/deep/c.txt"
        );
    }

    /// Deep-scan 35: a listed name that climbs out of the copied folder is
    /// caught on the raw relative part, as the destination would see it.
    #[test]
    fn a_listed_name_that_leaves_the_copied_folder_is_caught() {
        let roots = vec!["/data/".to_string()];
        assert!(!relative_leaves_the_root(&roots, "/data/sub/a.txt"));
        assert!(!relative_leaves_the_root(&roots, "/data/a..b.txt"));
        assert!(relative_leaves_the_root(&roots, "/data/../etc/passwd"));
        assert!(relative_leaves_the_root(&roots, "/data/sub/../../x"));
        assert!(relative_leaves_the_root(&roots, "/data/sub\\..\\..\\x"));
        assert!(relative_leaves_the_root(&roots, "/data/./a.txt"));
    }

    /// Deep-scan 35, through the planner: an entry a listing names outside
    /// the copied folder is never planned.
    #[tokio::test]
    async fn the_planner_refuses_a_listed_name_that_leaves_the_folder() {
        use crate::providers::RemoteEntry;
        use crate::sync_core::scan::tests::WalkTreeProvider;
        use std::collections::HashMap;
        let request = CrossProfileTransferRequest {
            source_profile: "source".into(),
            dest_profile: "dest".into(),
            source_path: "/src".into(),
            dest_path: "/out".into(),
            recursive: true,
            dry_run: true,
            skip_existing: false,
        };
        let mut dest = WalkTreeProvider::new(HashMap::new(), false);
        let mut source = WalkTreeProvider::new(
            HashMap::from([(
                "/src".into(),
                vec![
                    RemoteEntry::file("ok".into(), "/src/ok".into(), 1),
                    RemoteEntry::file("passwd".into(), "/src/../etc/passwd".into(), 1),
                ],
            )]),
            false,
        );
        // The source walk refuses a listing that names an entry outside the
        // path it walks (`outside_root`), and the planner's own check refuses
        // what reaches it; a walk that dropped the entry would plan only the
        // rest. In every case it is never planned and nothing is written.
        match plan_transfer(&mut source, &mut dest, &request).await {
            Err(ProviderError::InvalidPath(_)) => {}
            Ok(plan) => {
                let planned: Vec<_> = plan
                    .entries
                    .iter()
                    .map(|entry| (entry.source_path.as_str(), entry.dest_path.as_str()))
                    .collect();
                assert_eq!(planned, [("/src/ok", "/out/ok")]);
            }
            Err(other) => assert!(
                other.to_string().contains("outside the path being walked"),
                "unexpected error: {other}"
            ),
        }
        assert_eq!(dest.writes.load(std::sync::atomic::Ordering::Relaxed), 0);

        // A `..` the walk resolves inside the folder (`/src/sub/../ok2` is
        // `/src/ok2` to it) still reaches the planner, whose own check
        // refuses the plan: the relative part would be appended as is.
        let mut source = WalkTreeProvider::new(
            HashMap::from([(
                "/src".into(),
                vec![
                    RemoteEntry::file("ok".into(), "/src/ok".into(), 1),
                    RemoteEntry::file("ok2".into(), "/src/sub/../ok2".into(), 1),
                ],
            )]),
            false,
        );
        assert!(matches!(
            plan_transfer(&mut source, &mut dest, &request).await,
            Err(ProviderError::InvalidPath(_))
        ));
        assert_eq!(dest.writes.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn map_dest_path_dest_without_trailing_slash() {
        let dest = map_dest_path(&["/src/".to_string()], "/src/file.txt", "/dst");
        assert_eq!(dest, "/dst/file.txt");
    }

    #[test]
    fn map_dest_path_accepts_provider_canonical_root() {
        let roots = source_root_candidates("cli_test/copilot", "/home/ftp/cli_test/copilot");
        let dest = map_dest_path(&roots, "/home/ftp/cli_test/copilot/sub/file.txt", "/backup");
        assert_eq!(dest, "/backup/sub/file.txt");
    }

    /// A cross-profile copy plans the files its walk of the source folder
    /// finds and copies each one to the destination. The walk queued every
    /// folder a listing named: through a folder listed inside itself it
    /// planned `b.txt` once per level, through one listed as `/` it planned
    /// the account root's files, a file named twice was copied twice, and
    /// `/elsewhere/big.bin` was copied as one of the folder's. It plans each
    /// file under the folder once, and a listing that names a folder it
    /// cannot follow fails the plan: a copy that leaves part of the folder
    /// behind must not report success.
    #[tokio::test]
    async fn a_copy_plans_each_file_under_the_folder_once_or_fails() {
        for shape in crate::sync_core::scan::tests::stray_listings() {
            let case = shape.case;
            let mut source = shape.provider();
            let planned = collect_source_entries(&mut source, "/root", true).await;
            if shape.refused > 0 {
                let err = planned.expect_err(case).to_string();
                assert!(err.contains("cannot transfer /root whole"), "{case}: {err}");
                continue;
            }
            let mut paths: Vec<String> = planned
                .unwrap_or_else(|e| panic!("{case}: {e}"))
                .into_iter()
                .map(|entry| entry.source_path)
                .collect();
            paths.sort();
            assert_eq!(paths, shape.file_paths(), "{case}");
        }
    }

    /// A copy of the account root (`/`, the virtual root) walks it the same
    /// way: a folder listed inside itself is refused, not walked to the cap.
    #[tokio::test]
    async fn a_copy_of_the_account_root_fails_on_a_folder_listed_inside_itself() {
        let shape = crate::sync_core::scan::tests::stray_listings()
            .into_iter()
            .next()
            .expect("the first shape");
        let mut dirs = shape.dirs.clone();
        let root = dirs.remove("/root").expect("the root listing");
        dirs.insert("/".to_string(), root);
        let mut source = crate::sync_core::scan::tests::WalkTreeProvider::new(dirs, false);
        let err = collect_source_entries(&mut source, "/", true)
            .await
            .expect_err("a folder listed inside itself")
            .to_string();
        assert!(err.contains("cannot transfer / whole"), "{err}");
    }

    #[test]
    fn deep_file_parent_chain_includes_every_ancestor() {
        let parent = remote_parent_dir("/nested/deep/deeper/tiny.txt").expect("parent");
        assert_eq!(
            crate::community_benchmark::benchmark_mkdir_ladder(&parent),
            vec![
                "/nested".to_string(),
                "/nested/deep".to_string(),
                "/nested/deep/deeper".to_string(),
            ]
        );
        assert!(remote_parent_dir("/tiny.txt").is_none());
    }

    #[test]
    fn tally_gap_is_the_planned_files_with_no_outcome() {
        assert_eq!(transfer_tally_gap(9, 8, 0, 0), 1);
        assert_eq!(transfer_tally_gap(9, 7, 1, 1), 0);
        assert_eq!(transfer_tally_gap(3, 4, 0, 0), 0);
    }

    #[test]
    fn named_failures_stay_and_the_gap_adds_one_unnamed_row() {
        let named = CrossProfileFileFailure {
            source_path: "/src/a".to_string(),
            dest_path: "/dst/a".to_string(),
            error: "write failed".to_string(),
        };
        assert_eq!(
            failures_with_tally_gap(vec![named.clone()], 0),
            vec![named.clone()]
        );
        let with_gap = failures_with_tally_gap(vec![named.clone()], 2);
        assert_eq!(with_gap.len(), 2);
        assert_eq!(with_gap[0], named);
        assert_eq!(with_gap[1].source_path, "");
        assert_eq!(with_gap[1].dest_path, "");
        assert_eq!(
            with_gap[1].error,
            "2 planned file(s) left the run without a result"
        );
    }

    #[test]
    fn raw_crypt_marker_names_the_overlay_file() {
        let marker = CrossProfileTransferEntry {
            source_path: "/vault/.aerocrypt.tsv".into(),
            dest_path: "/dst/.aerocrypt.tsv".into(),
            display_name: ".aerocrypt.tsv".into(),
            size: 12,
            modified: None,
            is_dir: false,
        };
        let plain = CrossProfileTransferEntry {
            display_name: "notes.txt".into(),
            source_path: "/vault/notes.txt".into(),
            ..marker.clone()
        };
        assert!(plan_includes_raw_crypt_marker(&[marker]));
        assert!(!plan_includes_raw_crypt_marker(&[plain]));
    }

    /// S3 (and any prefix store) answers `stat` of a folder with NotFound
    /// when the folder is only a common prefix. `ls` lists it. The plan must
    /// follow the listing.
    #[tokio::test]
    async fn a_prefix_that_lists_but_does_not_stat_is_still_planned() {
        use crate::providers::types::RemoteEntry;
        use crate::sync_core::scan::tests::WalkTreeProvider;

        let mut source = WalkTreeProvider::new(
            std::collections::HashMap::from([(
                "/data".to_string(),
                vec![RemoteEntry::file(
                    "tiny.txt".into(),
                    "/data/tiny.txt".into(),
                    4,
                )],
            )]),
            false,
        );
        source.stat_misses.insert("/data".to_string());

        let planned = collect_source_entries(&mut source, "/data", true)
            .await
            .expect("prefix listing is a directory");
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].source_path, "/data/tiny.txt");
    }

    #[tokio::test]
    async fn a_plan_that_contains_the_aerocrypt_marker_is_refused() {
        use crate::providers::types::RemoteEntry;
        use crate::sync_core::scan::tests::WalkTreeProvider;

        let mut source = WalkTreeProvider::new(
            std::collections::HashMap::from([(
                "/vault".to_string(),
                vec![RemoteEntry::file(
                    ".aerocrypt.tsv".into(),
                    "/vault/.aerocrypt.tsv".into(),
                    20,
                )],
            )]),
            false,
        );
        let mut dest = WalkTreeProvider::new(std::collections::HashMap::new(), false);
        let request = CrossProfileTransferRequest {
            source_profile: "crypt".into(),
            dest_profile: "plain".into(),
            source_path: "/vault".into(),
            dest_path: "/out".into(),
            recursive: true,
            dry_run: true,
            skip_existing: false,
        };
        let err = plan_transfer(&mut source, &mut dest, &request)
            .await
            .expect_err("raw marker")
            .to_string();
        assert!(err.contains("overlay not applied"), "{err}");
    }

    /// The README says that AeroFTP tries to remove the temporary file of a
    /// copy when the copy ends, also after an error or a stop. Where the
    /// removal can succeed, as here, no file is left.
    #[tokio::test]
    async fn the_temporary_file_is_gone_after_a_copy_an_error_and_a_stop() {
        use crate::providers::RemoteEntry;
        use crate::sync_core::scan::tests::WalkTreeProvider;
        use std::collections::HashMap;

        for (case, wanted) in [
            ("copy", None),
            ("error", Some("is not on the destination")),
            ("stop", Some("cancelled by user")),
        ] {
            let mut source = WalkTreeProvider::new(
                HashMap::from([(
                    "/src".into(),
                    vec![RemoteEntry::file("a".into(), "/src/a".into(), 4)],
                )]),
                false,
            );
            let mut dest = WalkTreeProvider::new(HashMap::new(), false);
            let options = CrossProfileCopyOptions::default();
            match case {
                // `stat` finds the file after the upload.
                "copy" => {
                    dest.unlistable.insert("/out/a".into());
                }
                "stop" => source.stop = Some(options.cancel_token.clone()),
                _ => {}
            }

            let result = copy_one_file_with_options(
                &mut source,
                &mut dest,
                "/src/a",
                "/out/a",
                None,
                options,
            )
            .await;

            match wanted {
                None => assert_eq!(result.expect("the copy succeeds"), CopyFileOutcome::Copied),
                Some(text) => {
                    let err = result.expect_err(case).to_string();
                    assert!(err.contains(text), "{case}: {err}");
                }
            }
            let staged = source.staged.lock().unwrap().clone();
            assert_eq!(staged.len(), 1, "{case}: one temporary file was written");
            assert!(
                !std::path::Path::new(&staged[0]).exists(),
                "{case}: {} was left behind",
                staged[0]
            );
        }
    }

    struct CreateOnlyMock {
        stat_mode: CreateOnlyStatMode,
        can_create_only: bool,
        create_only_exists: bool,
        confirm_not_found: bool,
        fail_download_already_exists: bool,
        upload_calls: usize,
        create_only_calls: usize,
        stat_calls: usize,
        /// The staged files an upload was given, and whether another user of
        /// the computer could read each.
        #[cfg(unix)]
        staged: Vec<(String, bool)>,
    }

    #[derive(Clone, Copy)]
    enum CreateOnlyStatMode {
        NotSupported,
        NotFound,
        PermissionDenied,
    }

    impl CreateOnlyMock {
        fn new(
            stat_mode: CreateOnlyStatMode,
            can_create_only: bool,
            create_only_exists: bool,
        ) -> Self {
            Self {
                stat_mode,
                can_create_only,
                create_only_exists,
                confirm_not_found: false,
                fail_download_already_exists: false,
                upload_calls: 0,
                create_only_calls: 0,
                stat_calls: 0,
                #[cfg(unix)]
                staged: Vec::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for CreateOnlyMock {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::ImageKit
        }
        fn display_name(&self) -> String {
            "create-only-mock".into()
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
        async fn list(
            &mut self,
            _path: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            Ok(Vec::new())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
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
            local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            if self.fail_download_already_exists {
                return Err(ProviderError::AlreadyExists(
                    "source 409 AlreadyExists during download_checked".into(),
                ));
            }
            // As a real provider does: a temporary beside it, then a rename.
            crate::providers::atomic_write::write_whole(local_path, b"hello")
                .await
                .map_err(ProviderError::IoError)
        }
        async fn download_checked(
            &mut self,
            remote_path: &str,
            local_path: &str,
            _size_hint: Option<u64>,
            on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.download(remote_path, local_path, on_progress).await
        }
        async fn download_to_bytes(
            &mut self,
            _remote_path: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            Ok(b"hello".to_vec())
        }
        async fn upload(
            &mut self,
            local_path: &str,
            _remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            #[cfg(unix)]
            self.staged.push((
                local_path.to_string(),
                crate::util::scratch::others_can_read(Path::new(local_path)),
            ));
            #[cfg(not(unix))]
            let _ = local_path;
            self.upload_calls += 1;
            Ok(())
        }
        fn supports_upload_if_absent(&self) -> bool {
            self.can_create_only
        }
        async fn upload_if_absent(
            &mut self,
            _local_path: &str,
            remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.create_only_calls += 1;
            if self.create_only_exists {
                Err(ProviderError::AlreadyExists(remote_path.into()))
            } else {
                Ok(())
            }
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(
            &mut self,
            path: &str,
        ) -> Result<crate::providers::RemoteEntry, ProviderError> {
            self.stat_calls += 1;
            let mode = if self.stat_calls > 1 && self.confirm_not_found {
                CreateOnlyStatMode::NotFound
            } else {
                self.stat_mode
            };
            match mode {
                CreateOnlyStatMode::NotSupported => Err(ProviderError::NotSupported(format!(
                    "cannot prove absence of {path}"
                ))),
                CreateOnlyStatMode::NotFound => Err(ProviderError::NotFound(path.into())),
                CreateOnlyStatMode::PermissionDenied => {
                    Err(ProviderError::PermissionDenied("stat acl denied".into()))
                }
            }
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            Ok(self.stat(path).await?.size)
        }
        async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
            Ok(false)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("create-only-mock".into())
        }
    }

    fn create_only_test_entry() -> CrossProfileTransferEntry {
        CrossProfileTransferEntry {
            source_path: "/src/f.bin".into(),
            dest_path: "/dst/f.bin".into(),
            display_name: "f.bin".into(),
            size: 5,
            modified: None,
            is_dir: false,
        }
    }

    /// The file a copy stages had the permissions of any new file once its
    /// download took its name, in a temporary folder everybody can enter.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_other_user_can_read_the_file_a_copy_stages() {
        let mut source = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        let mut dest = CreateOnlyMock::new(CreateOnlyStatMode::NotSupported, false, false);
        copy_one_file(&mut source, &mut dest, "/src/f.bin", "/dst/f.bin", None)
            .await
            .expect("the copy succeeds");
        let [(path, readable)] = dest.staged.as_slice() else {
            panic!("one upload: {:?}", dest.staged);
        };
        assert!(!readable, "another user could read {path}");
        assert!(!std::path::Path::new(path).exists(), "{path} was left");
    }

    #[tokio::test]
    async fn skip_existing_create_only_supported_absent_file_uses_upload_if_absent() {
        let entry = create_only_test_entry();
        let mut dest = CreateOnlyMock::new(CreateOnlyStatMode::NotSupported, true, false);
        let decision = skip_existing_decision(None, &mut dest, &entry.dest_path, &entry)
            .await
            .expect("NotSupported with upload_if_absent is CreateOnly");
        assert_eq!(decision, SkipExistingDecision::CreateOnly);

        let mut src = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        let outcome = copy_one_file_if_absent(&mut src, &mut dest, &entry)
            .await
            .expect("create-only upload succeeds");
        assert_eq!(outcome, CopyFileOutcome::Copied);
        assert_eq!(dest.create_only_calls, 1);
        assert_eq!(
            dest.stat_calls, 2,
            "upload_if_absent is followed by confirm stat"
        );
        assert_eq!(
            dest.upload_calls, 0,
            "create-only must never call overwriting upload"
        );
    }

    #[tokio::test]
    async fn skip_existing_create_only_already_exists_skips_without_overwriting() {
        let entry = create_only_test_entry();
        let mut dest = CreateOnlyMock::new(CreateOnlyStatMode::NotSupported, true, true);
        let decision = skip_existing_decision(None, &mut dest, &entry.dest_path, &entry)
            .await
            .expect("NotSupported with upload_if_absent is CreateOnly");
        assert_eq!(decision, SkipExistingDecision::CreateOnly);

        let mut src = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        let outcome = copy_one_file_if_absent(&mut src, &mut dest, &entry)
            .await
            .expect("AlreadyExists maps to skip outcome");
        assert_eq!(outcome, CopyFileOutcome::SkippedExisting);
        assert_eq!(dest.create_only_calls, 1);
        assert_eq!(
            dest.stat_calls, 1,
            "no post-upload stat when create-only skipped"
        );
        assert_eq!(
            dest.upload_calls, 0,
            "existing file must not be overwritten"
        );
    }

    #[tokio::test]
    async fn skip_existing_create_only_source_already_exists_fails_not_skips() {
        let entry = create_only_test_entry();
        let mut dest = CreateOnlyMock::new(CreateOnlyStatMode::NotSupported, true, false);
        let decision = skip_existing_decision(None, &mut dest, &entry.dest_path, &entry)
            .await
            .expect("probe still resolves to CreateOnly");
        assert_eq!(decision, SkipExistingDecision::CreateOnly);

        let mut src = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        src.fail_download_already_exists = true;
        let result = copy_one_file_if_absent(&mut src, &mut dest, &entry).await;
        assert!(
            matches!(result, Err(ProviderError::AlreadyExists(ref m)) if m.contains("source 409 AlreadyExists")),
            "source AlreadyExists must propagate as Err, got {result:?}"
        );
        assert_eq!(dest.create_only_calls, 0, "upload_if_absent never called");
        assert_eq!(dest.upload_calls, 0, "upload never called");
    }

    #[tokio::test]
    async fn skip_existing_create_only_post_upload_confirm_not_found_fails() {
        let entry = create_only_test_entry();

        // Sequential stat: NotSupported (probe), NotFound (confirm) -> fail.
        let mut missing = CreateOnlyMock::new(CreateOnlyStatMode::NotSupported, true, false);
        missing.confirm_not_found = true;
        assert_eq!(
            skip_existing_decision(None, &mut missing, &entry.dest_path, &entry)
                .await
                .unwrap(),
            SkipExistingDecision::CreateOnly
        );
        let mut src = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        let result = copy_one_file_if_absent(&mut src, &mut missing, &entry).await;
        let err = result.expect_err("post-upload NotFound must fail the copy");
        assert!(err.to_string().contains("not on the destination"), "{err}");
        assert_eq!(missing.create_only_calls, 1);
        assert_eq!(missing.stat_calls, 2);
        assert_eq!(missing.upload_calls, 0, "never calls overwriting upload");

        // Sequential stat: NotSupported (probe), NotSupported (confirm) -> succeed.
        let mut unsupported = CreateOnlyMock::new(CreateOnlyStatMode::NotSupported, true, false);
        assert_eq!(
            skip_existing_decision(None, &mut unsupported, &entry.dest_path, &entry)
                .await
                .unwrap(),
            SkipExistingDecision::CreateOnly
        );
        let mut src2 = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        let outcome = copy_one_file_if_absent(&mut src2, &mut unsupported, &entry)
            .await
            .expect("NotSupported on post-upload stat is tolerated");
        assert_eq!(outcome, CopyFileOutcome::Copied);
        assert_eq!(unsupported.create_only_calls, 1);
        assert_eq!(unsupported.stat_calls, 2);
        assert_eq!(unsupported.upload_calls, 0);
    }

    #[tokio::test]
    async fn skip_existing_not_supported_without_create_only_fails_closed() {
        let entry = create_only_test_entry();
        let mut dest = CreateOnlyMock::new(CreateOnlyStatMode::NotSupported, false, false);
        let decision = skip_existing_decision(None, &mut dest, &entry.dest_path, &entry).await;
        assert!(matches!(
            decision,
            Err(ProviderError::NotSupported(ref msg)) if msg.contains("cannot prove absence")
        ));
        assert_eq!(dest.create_only_calls, 0);
        assert_eq!(dest.upload_calls, 0);

        // Defense in depth: even if called directly, create_only refuses an
        // unsupported backend without calling upload or upload_if_absent.
        let options = CrossProfileCopyOptions {
            create_only: true,
            ..Default::default()
        };
        let mut src = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        let result = copy_one_file_with_options(
            &mut src,
            &mut dest,
            &entry.source_path,
            &entry.dest_path,
            entry.modified.as_deref(),
            options,
        )
        .await;
        assert!(matches!(result, Err(ProviderError::NotSupported(_))));
        assert_eq!(dest.create_only_calls, 0);
        assert_eq!(dest.upload_calls, 0);

        // Non-NotSupported stat errors stay fail-closed even with create-only.
        let mut denied = CreateOnlyMock::new(CreateOnlyStatMode::PermissionDenied, true, false);
        assert!(matches!(
            skip_existing_decision(None, &mut denied, &entry.dest_path, &entry).await,
            Err(ProviderError::PermissionDenied(_))
        ));
        assert_eq!(denied.create_only_calls, 0);
        assert_eq!(denied.upload_calls, 0);

        // NotFound still resolves to ordinary Copy (classic upload path).
        let mut missing = CreateOnlyMock::new(CreateOnlyStatMode::NotFound, false, false);
        assert_eq!(
            skip_existing_decision(None, &mut missing, &entry.dest_path, &entry)
                .await
                .unwrap(),
            SkipExistingDecision::Copy
        );
    }
}
