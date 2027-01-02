//! Local and remote directory scanning with excludes, depth caps, and entry
//! caps. Used by sync / check / reconcile and by the MCP tools that expose
//! the same operations.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::walk_scope::{listed_parent, walk_path_key, WalkScope, WalkStep, MAX_ROOT_SPELLINGS};
use crate::provider_transfer_executor::ProviderListSessionModel;
use crate::providers::{ProviderError, StorageProvider};
use crate::transfer_dag::{
    DagObserver, ResourceRequest, TransferBudget, TransferResourceManager,
    TransferSessionPoolHandle,
};
use sha2::Digest;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

/// Soft cap on the number of entries returned from a single scan. Matches
/// the CLI cap so both front-ends behave identically.
pub(crate) const MAX_SCAN_ENTRIES: usize = 500_000;

/// Maximum directory depth when recursing the remote tree.
pub const DEFAULT_SCAN_DEPTH: usize = 100;

/// Minimum gap between periodic scan-progress notifications. Matches the
/// transfer progress throttle so a large tree streams a moving counter
/// instead of jumping straight to the final value (the O-3 regression of
/// the clone-pool scan path, which has no `AppHandle`).
const SCAN_PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);

/// A local file captured by `scan_local_tree`.
#[derive(Debug, Clone)]
pub struct LocalEntry {
    pub rel_path: String,
    pub size: u64,
    pub mtime: Option<String>,
    pub sha256: Option<String>,
}

impl LocalEntry {
    /// This file as a later step compares it with what is on disk by then.
    pub(crate) fn seen(&self) -> crate::providers::seen_local::SeenLocal {
        crate::providers::seen_local::SeenLocal::from_scan(Some((self.size, self.mtime.as_deref())))
    }
}

/// A remote file captured by `scan_remote_tree`.
#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub rel_path: String,
    pub size: u64,
    pub mtime: Option<String>,
    /// Optional server-side hash. Populated when `ScanOptions::compute_remote_checksum`
    /// is set AND the provider implements `checksum()`. Algorithm is chosen
    /// by `pick_preferred_checksum` (SHA-256 preferred, then SHA-1, then MD5).
    pub checksum_alg: Option<String>,
    pub checksum_hex: Option<String>,
}

/// A directory actually named by the remote tree, including empty folders.
#[derive(Debug, Clone)]
pub struct RemoteDirectoryEntry {
    pub rel_path: String,
}

/// Compare needs both kinds of entries; transfer callers keep the files-only API.
pub struct RemoteScanInventory {
    pub files: Vec<RemoteEntry>,
    pub directories: Vec<RemoteDirectoryEntry>,
    pub completeness: ScanCompleteness,
    pub boundaries: ScanBoundaries,
}

/// Shared scan tuning.
#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// Trusted caller policy; None preserves unrestricted GUI/CLI behavior.
    pub local_access: Option<Arc<super::access::LocalAccessScope>>,
    /// Max recursion depth (None = default 100). 0 means root only.
    pub max_depth: Option<usize>,
    /// Glob patterns to exclude (compiled internally once).
    pub exclude_patterns: Vec<String>,
    /// If present, only entries whose rel_path is in this set pass the filter.
    pub files_from: Option<HashSet<String>>,
    /// Compute a streaming SHA-256 for each local file.
    pub compute_checksum: bool,
    /// Request server-side checksums for each remote file.
    ///
    /// Gated at call-time by `provider.supports_checksum()`: on unsupported
    /// providers the flag is silently ignored (comparison falls back to size).
    pub compute_remote_checksum: bool,
    /// Override the 500 000 entry cap (None = use the default).
    pub max_entries: Option<usize>,
    /// Paths that should always be skipped regardless of excludes.
    /// Used to skip the bisync snapshot file when syncing a tree.
    pub skip_filenames: Vec<String>,
    /// Directories listed at once on a provider whose list pool allows it
    /// (`--checkers`); `None` means [`DEFAULT_SCAN_CHECKERS`]. A single-session
    /// provider walks one directory at a time whatever the value.
    pub checkers: Option<usize>,
    /// Force the portable BFS scanner even when a provider advertises a flat
    /// recursive list. AeroSync Compare uses this under an active crypt
    /// overlay so encrypted path segments are gathered in the same shape as
    /// the regular provider browser.
    pub disable_recursive_fastpath: bool,
    /// Upper bound on listing one directory, the transport retry included
    /// (`None` = no bound beyond the provider's own timeouts). A listing that
    /// runs past it is a directory the walk could not list: counted in
    /// `list_errors` like any other failure, its siblings still walked. The
    /// used-storage scan sets it so one server that stops answering on one
    /// folder costs that folder, not the figure (#958, #960).
    pub dir_list_timeout: Option<std::time::Duration>,
    /// Leave symbolic links out entirely, files and directories alike, and
    /// record no skipped link for them. A used-storage figure counts what the
    /// tree itself occupies, and a link's target is counted where it lives:
    /// following one lets a link to `.` or `..` inflate the figure. A sync
    /// keeps the default, since it needs the links it does not follow named.
    pub skip_symlinks: bool,
    /// Spend `max_entries` on the directories the listings name as well as on
    /// the files kept, so a tree made only of folders (or a listing of millions
    /// of them) stops at the cap with `entry_cap` instead of growing the queue
    /// without bound. The used-storage scan sets it, as its own loop always
    /// counted files plus folders; a sync keeps the default, files only.
    pub count_dirs_against_cap: bool,
    /// Report remote BFS totals through `DagObserver::on_scan_totals` without
    /// retaining file entries across directories. Used-storage scans need only
    /// sums; sync/compare callers keep the default and receive every file.
    /// This mode bypasses the recursive fast path to keep the same contract.
    pub remote_totals_only: bool,
}

impl ScanOptions {
    /// A path the local-path policy refuses is counted, never named.
    fn may_name(&self, rel_path: &str) -> bool {
        self.local_access
            .as_deref()
            .is_none_or(|scope| scope.validate_relative(rel_path).is_ok())
    }

    /// The compiled exclude list ([`crate::sync_exclude`], the matcher the GUI
    /// shares). The scans cannot return an error, so the CLI compiles the list
    /// before it scans and reports an invalid pattern; if one ever reaches a
    /// scan it fails closed: every path excluded, and the scan reported
    /// incomplete so no orphan delete trusts the empty result.
    pub fn excludes_or_everything(&self) -> crate::sync_exclude::ExcludeMatcher {
        let result = if self.remote_totals_only {
            crate::sync_exclude::ExcludeMatcher::new(&self.exclude_patterns)
        } else {
            crate::sync_exclude::ExcludeMatcher::for_sync(&self.exclude_patterns)
        };
        result.unwrap_or_else(|e| {
            tracing::error!("{e}: the scan excludes every path and reports itself incomplete");
            crate::sync_exclude::ExcludeMatcher::everything()
        })
    }
}

/// GAP-9f: derive a path relative to `root` from a provider-returned absolute
/// path. Returns `None` when `abs_path` does not sit under `root` (the caller
/// then abandons the fast-path and walks the BFS instead).
fn rel_from_abs(abs_path: &str, root: &str) -> Option<String> {
    let p = abs_path.trim_matches('/');
    let r = root.trim_matches('/');
    if r.is_empty() {
        return if p.is_empty() {
            None
        } else {
            Some(p.to_string())
        };
    }
    if p == r {
        // The scan root itself, not a child entry.
        return None;
    }
    p.strip_prefix(&format!("{}/", r)).map(|s| s.to_string())
}

/// GAP-9f: convert a provider-native flat recursive listing
/// (`provider_list_recursive_fastpath`) into the scan's `RemoteEntry` rows,
/// applying the same exclude / skip / files_from / cap filters the BFS path
/// applies. Directories are dropped (the scan result is files-only, exactly
/// like the BFS) and symlinks are returned as skipped links.
///
/// Returns `None` when any file entry's path cannot be made relative to
/// `root`: that means the flat listing and the root disagree, so the BFS is
/// the safe choice rather than a silently-incomplete tree.
fn adapt_fastpath_entries(
    entries: Vec<crate::providers::RemoteEntry>,
    root: &str,
    opts: &ScanOptions,
) -> Option<(Vec<RemoteEntry>, Vec<SkippedLink>, Vec<UnseenPath>)> {
    let excludes = opts.excludes_or_everything();
    let cap = opts.max_entries.unwrap_or(MAX_SCAN_ENTRIES);
    let depth = opts.max_depth.unwrap_or(DEFAULT_SCAN_DEPTH);
    let mut results = Vec::new();
    let mut skipped_links = Vec::new();
    let mut unseen: Vec<UnseenPath> = Vec::new();
    let mut stopped_at: HashSet<String> = HashSet::new();
    if excludes.excludes_everything() {
        // An invalid exclude list: let the BFS path report the scan incomplete.
        return None;
    }
    for entry in entries {
        // An excluded path is dropped before anything else, as the BFS prunes
        // it: it never becomes a depth-limit boundary or a skipped link.
        if rel_from_abs(&entry.path, root)
            .filter(|rel| !rel.is_empty())
            .is_some_and(|rel| excludes.is_excluded(&rel))
        {
            continue;
        }
        // The BFS lists a directory only while its depth is below the limit, so
        // an entry below that level sits under the directory the walk stops at.
        // Name that directory once, as the BFS does, and keep nothing under it:
        // a flat listing that answered past the limit left every entry below it
        // with no counterpart on a side that stopped at the limit, which reads
        // as missing there.
        if let Some(rel) = rel_from_abs(&entry.path, root).filter(|rel| !rel.is_empty()) {
            let components = rel.split('/').count();
            let stops_here = entry.is_dir && !entry.is_symlink && components == depth;
            if components > depth || stops_here {
                let stop: String = rel.split('/').take(depth).collect::<Vec<_>>().join("/");
                if stopped_at.insert(stop.clone()) {
                    // A limit that stops at the root leaves the whole tree
                    // unseen, which the caller reads from the empty path.
                    unseen.push(UnseenPath {
                        rel_path: stop,
                        reason: "depth_limit",
                        // The walk stops AT a directory: what it did not see
                        // sits under it.
                        is_dir: Some(true),
                    });
                    if results.len() + skipped_links.len() + unseen.len() >= cap {
                        break;
                    }
                }
                continue;
            }
        }
        if entry.is_symlink {
            // Listed and not followed, as the BFS treats a link to a directory,
            // and reported so a sync leaves the link's path alone.
            if let Some(rel) = rel_from_abs(&entry.path, root).filter(|rel| !rel.is_empty()) {
                tracing::warn!(
                    "[scan_remote_tree] fast-path skipping symlink {} -> {}: not followed",
                    rel,
                    entry.link_target.as_deref().unwrap_or("?")
                );
                skipped_links.push(SkippedLink {
                    rel_path: rel,
                    link_target: entry.link_target.clone(),
                    // A flat listing reports links to files as well as to
                    // directories, so the type comes from the entry, which the
                    // provider typed for us.
                    is_dir: Some(entry.is_dir),
                });
                if results.len() + skipped_links.len() + unseen.len() >= cap {
                    break;
                }
            }
            continue;
        }
        if entry.is_dir {
            continue;
        }
        let rel = match rel_from_abs(&entry.path, root) {
            Some(rel) if !rel.is_empty() => rel,
            _ => {
                tracing::info!(
                    "[scan_remote_tree] fast-path entry {} is not under root {}, falling back to BFS",
                    entry.path,
                    root
                );
                return None;
            }
        };
        // SEC: same traversal guard as the BFS path. A flat listing whose object
        // key resolves to a `..`-bearing relative path must not reach the
        // download sink; drop the single offending entry rather than the whole
        // fast-path (the rest of the listing is still usable).
        if let Err(reason) = crate::sync::validate_relative_path(&rel) {
            tracing::warn!(
                "[scan_remote_tree] fast-path skipping entry {} under {}: {}",
                entry.path,
                root,
                reason
            );
            continue;
        }
        if opts.skip_filenames.iter().any(|name| name == &entry.name) {
            continue;
        }
        if let Some(ref set) = opts.files_from {
            if !set.contains(rel.as_str()) {
                continue;
            }
        }
        results.push(RemoteEntry {
            rel_path: rel,
            size: entry.size,
            mtime: entry.modified,
            checksum_alg: None,
            checksum_hex: None,
        });
        if results.len() + skipped_links.len() + unseen.len() >= cap {
            break;
        }
    }
    Some((results, skipped_links, unseen))
}

/// GAP-9f: attempt the provider-native single-shot recursive listing for the
/// compare scan. Returns `Some(rows)` only for S3, whose flat
/// `ListObjectsV2` carries full object keys; WebDAV's `Depth: infinity`
/// flattens nested paths (`structured_paths = false`), so it is left to the
/// BFS and never asked: a server that does not answer it would hold every
/// scan for the whole header wait. `None` means "no fast-path, use the BFS".
async fn try_recursive_fastpath(
    provider: &mut Box<dyn StorageProvider>,
    remote_root: &str,
    opts: &ScanOptions,
    directory_rows: Option<&mut Vec<RemoteDirectoryEntry>>,
    boundaries: &mut ScanBoundaries,
) -> Option<(Vec<RemoteEntry>, Vec<SkippedLink>, Vec<UnseenPath>, bool)> {
    if provider
        .as_any_mut()
        .is::<crate::providers::webdav::WebDavProvider>()
    {
        return None;
    }
    let listing = crate::used_scan::provider_list_recursive_fastpath(provider, remote_root).await?;
    if !listing.structured_paths {
        return None;
    }
    let mut truncated = listing.truncated;
    let mut file_options = opts.clone();
    if let Some(rows) = directory_rows {
        let (directories, cut) = fastpath_directory_rows(&listing.entries, remote_root, opts)?;
        let room = opts
            .max_entries
            .unwrap_or(MAX_SCAN_ENTRIES)
            .saturating_sub(directories.len());
        *rows = directories;
        truncated |= cut;
        if room == 0 {
            return Some((Vec::new(), Vec::new(), Vec::new(), true));
        }
        file_options.max_entries = Some(room);
    }
    let excludes = opts.excludes_or_everything();
    for entry in &listing.entries {
        if let Some(rel) = rel_from_abs(&entry.path, remote_root) {
            if opts.may_name(&rel) {
                boundaries.note_saved_versions(&excludes, &rel, entry.is_dir);
            }
        }
    }
    let (results, links, unseen) =
        adapt_fastpath_entries(listing.entries, remote_root, &file_options)?;
    // The directory inventory spends part of the same cap as files/boundaries.
    truncated |= results.len() + links.len() + unseen.len()
        >= file_options.max_entries.unwrap_or(MAX_SCAN_ENTRIES);
    Some((results, links, unseen, truncated))
}

/// S3 has implicit parents as well as explicit empty-folder markers. Derive
/// parents before filtering leaves: a folder holding only excluded files still
/// exists. Excluded ancestors prune the whole branch. Never infer from local rows.
fn fastpath_directory_rows(
    entries: &[crate::providers::RemoteEntry],
    root: &str,
    opts: &ScanOptions,
) -> Option<(Vec<RemoteDirectoryEntry>, bool)> {
    let excludes = opts.excludes_or_everything();
    let cap = opts.max_entries.unwrap_or(MAX_SCAN_ENTRIES);
    let depth = opts.max_depth.unwrap_or(DEFAULT_SCAN_DEPTH);
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for entry in entries {
        let rel = match rel_from_abs(&entry.path, root) {
            Some(rel) => rel,
            None if crate::sync_core::walk_path_key(&entry.path)
                == crate::sync_core::walk_path_key(root) =>
            {
                continue
            }
            None => return None,
        };
        if crate::sync::validate_relative_path(&rel).is_err() {
            continue;
        }
        let parts: Vec<_> = rel.split('/').collect();
        let count = parts
            .len()
            .saturating_sub(usize::from(!entry.is_walkable_dir()));
        for n in 1..=count.min(depth) {
            let parent = parts[..n].join("/");
            if excludes.is_excluded(&parent) {
                break;
            }
            if seen.insert(parent.clone()) {
                if rows.len() >= cap {
                    return Some((rows, true));
                }
                rows.push(RemoteDirectoryEntry { rel_path: parent });
            }
        }
    }
    Some((rows, false))
}

/// A flat recursive listing as a scan result. `Some` from the fast path means
/// the provider returned the whole subtree in one call, and it degrades to
/// `None` on any error, so there are no per-directory failures to count. The
/// cap still bites though: `adapt_fastpath_entries` stops filling at
/// `max_entries`, counting the skipped links with the entries, and a listing cut
/// off at the cap is a truncated tree like any other. A cancel raised while the
/// listing ran does not cut it short, but the user asked the scan to stop, so
/// the result is a cancelled scan rather than a complete tree.
fn fastpath_scan(
    results: Vec<RemoteEntry>,
    links: Vec<SkippedLink>,
    unseen: Vec<UnseenPath>,
    raw_truncated: bool,
    opts: &ScanOptions,
    cancel: &Option<Arc<std::sync::atomic::AtomicBool>>,
) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
    let mut completeness = ScanCompleteness::default();
    let mut boundaries = ScanBoundaries {
        links,
        ..ScanBoundaries::default()
    };
    for path in unseen {
        // A limit that stops at the root leaves the whole tree unseen, which
        // `unseen` turns into a gap with no name.
        boundaries.unseen(&path.rel_path, path.reason, path.is_dir);
        completeness.truncated = true;
    }
    if raw_truncated {
        // The provider stopped its own listing before the end of the tree. What
        // it never listed has no path to name, and the depth filter above can
        // reduce everything that did arrive to a single named boundary, so
        // counting boundaries would not see this at all.
        completeness.truncated = true;
        boundaries.unbounded.get_or_insert("entry_cap");
    }
    if results.len() + boundaries.len() >= opts.max_entries.unwrap_or(MAX_SCAN_ENTRIES) {
        completeness.truncated = true;
        boundaries.unbounded.get_or_insert("entry_cap");
    }
    if scan_cancelled(cancel) {
        record_cancelled(&mut completeness, &mut boundaries);
    }
    (results, completeness, boundaries)
}

/// Completeness signal for a tree scan.
///
/// A scan is INCOMPLETE when a directory listing failed (`list_errors > 0`) or
/// it was cut short at the entry cap (`truncated`). This matters for
/// delete-propagation: a file "missing" from an *incomplete* scan may simply be
/// un-listed rather than actually deleted on that side, so mirroring that
/// "missing" into a destructive delete is unsafe. Callers that delete orphans
/// must gate on [`ScanCompleteness::is_complete`]. CLAUDE-AV-B3-01.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCompleteness {
    /// Number of directory listings that failed during the scan.
    pub list_errors: usize,
    /// True if the scan stopped early at [`MAX_SCAN_ENTRIES`] / `max_entries`.
    pub truncated: bool,
}

impl ScanCompleteness {
    /// The scan saw the whole tree: no listing errors and no cap truncation.
    pub fn is_complete(&self) -> bool {
        self.list_errors == 0 && !self.truncated
    }
}

/// A symbolic link a scan listed and did not follow.
///
/// No walker follows a link to a directory (GAP-A02): syncing through one
/// would copy the target's tree under another name, and a link to `..` never
/// terminates. Whatever sits behind a link is therefore absent from that
/// side's scan, which is not the same as deleted.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkippedLink {
    /// The link itself, relative to the scan root.
    pub rel_path: String,
    /// What the link points to, when it could be read.
    pub link_target: Option<String>,
    /// Whether the link stands where a directory does. Recorded by the walk,
    /// which knows: a crypt overlay spells a directory name differently from a
    /// file name (rclone leaves directories without the `Off` suffix), so a
    /// consumer that has to decrypt this path cannot tell from the path itself
    /// without guessing, and guessing is how a bound ends up anchored to a path
    /// that does not exist.
    ///
    /// Not serialized: it helps the decoding inside this process, and the
    /// boundary lists that reach an agent through the MCP `sync_tree` result
    /// should not grow a key for that.
    /// `None` where the walk could not tell: a link whose target does not
    /// resolve stands for something nobody read. A consumer that needs the type
    /// must refuse such a path rather than assume one, because assuming "file"
    /// is what strips a suffix a directory never carried.
    #[serde(skip)]
    pub is_dir: Option<bool>,
}

impl SkippedLink {
    /// The link at `path` on this disk, named `rel_path` in the scan. Its
    /// target is not asked what it is: it can sit on a mount that does not
    /// answer, and the scan would wait for it.
    pub(crate) fn on_disk(path: &Path, rel_path: String) -> Self {
        Self {
            rel_path,
            link_target: std::fs::read_link(path)
                .ok()
                .map(|target| target.to_string_lossy().into_owned()),
            is_dir: None,
        }
    }
}

/// A path a scan could not see, so what sits at or under it is unknown.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnseenPath {
    /// The path, relative to the scan root.
    pub rel_path: String,
    /// Why it was not seen: `depth_limit`, `list_error` or `unreadable`; or,
    /// for a folder a listing named that the walk did not list (see
    /// [`WalkStep::reason`]), `loops_back`, `outside_root` or `already_listed`;
    /// or `download_stage`, a remote folder named like a download's private
    /// stage, which the local scan leaves out; or `duplicate_name`, a name the
    /// server holds more than once in one folder (see `doubled_names`).
    pub reason: &'static str,
    /// Whether the path stands where a directory does, for the same reason
    /// [`SkippedLink::is_dir`] carries it: only the walk knows, and a consumer
    /// that decrypts the name needs the type to spell it right.
    ///
    /// `None` where the walk genuinely could not tell, as for a link whose
    /// target did not resolve. A consumer that needs the type must refuse such
    /// a path rather than assume one: assuming "file" is what strips a suffix a
    /// directory never carried. Not serialized, like the field above.
    #[serde(skip)]
    pub is_dir: Option<bool>,
}

/// What a tree scan skipped or could not see, beyond the entries it returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanBoundaries {
    /// The first listing that failed and why: what a refusal can tell the user.
    pub first_failure: Option<String>,
    /// A listing failed in a way that leaves the session unusable, including
    /// one that was not the first. `first_failure` stays the first message.
    /// The typed [`is_transport_level`] result decides, not the rendered
    /// sentence. `aeroftp_check_tree` drops the pooled session from this flag
    /// and does not scan again.
    pub transport_failure: bool,
    /// Symbolic links the scan listed and did not follow.
    pub links: Vec<SkippedLink>,
    /// Paths the scan could not see: a directory at the depth limit or one that
    /// failed to list, an entry whose metadata could not be read.
    pub unseen: Vec<UnseenPath>,
    /// Set when the scan missed a part of the tree it cannot name (it did not
    /// see its root, was cancelled, cut off at the entry cap, lost its
    /// session, or was handed an exclude list that does not compile), so no
    /// run can be bounded around it.
    pub unbounded: Option<&'static str>,
    /// The scan root does not exist. That is an empty tree on the side a run
    /// writes to, so a sync into a new directory runs, and a missing source on
    /// the side it reads from, which refuses the run (see
    /// `crate::sync::refuse_missing_source_roots`).
    pub root_missing: bool,
    /// The folders of saved versions (`.aeroversions`) the walk left out by rule
    /// and not by the exclude list, the first [`SAVED_VERSIONS_NAMED`] of them.
    /// Not a gap: the scan is complete without them, and nothing is bounded
    /// around them.
    pub saved_versions: Vec<String>,
}

/// How many folders of saved versions a scan names.
const SAVED_VERSIONS_NAMED: usize = 1000;

/// The folders of saved versions a run did not copy, once and sorted: the ones
/// on the sides it reads from (`None` for a side it only writes to). A run
/// bounded by a list of files names a folder only when the list reaches into it.
pub fn saved_versions_left_out(
    sources: [Option<&ScanBoundaries>; 2],
    files_from: Option<&HashSet<String>>,
) -> Vec<String> {
    let asked_for = |folder: &str| {
        files_from.is_none_or(|files| {
            files.iter().any(|file| {
                file.strip_prefix(folder)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        })
    };
    let mut folders: Vec<String> = sources
        .into_iter()
        .flatten()
        .flat_map(|side| side.saved_versions.iter())
        .filter(|folder| asked_for(folder))
        .cloned()
        .collect();
    folders.sort();
    folders.dedup();
    folders
}

impl ScanBoundaries {
    /// Name the folder of saved versions an excluded `rel_path` is, or sits in.
    pub fn note_saved_versions(
        &mut self,
        excludes: &crate::sync_exclude::ExcludeMatcher,
        rel_path: &str,
        is_dir: bool,
    ) {
        if let Some(folder) = excludes.saved_versions_folder(rel_path, is_dir) {
            self.add_saved_versions(folder);
        }
    }

    fn add_saved_versions(&mut self, folder: &str) {
        if self.saved_versions.len() < SAVED_VERSIONS_NAMED
            && !self.saved_versions.iter().any(|named| named == folder)
        {
            self.saved_versions.push(folder.to_string());
        }
    }

    /// How many boundaries the scan recorded; they count against its entry cap.
    fn len(&self) -> usize {
        self.links.len() + self.unseen.len()
    }

    /// Record a path the scan did not see. The scan root has no path to bound a
    /// run around: a root the scan did not see leaves the whole tree unseen, a
    /// gap with no name.
    pub(crate) fn unseen(&mut self, rel_path: &str, reason: &'static str, is_dir: Option<bool>) {
        if rel_path.is_empty() {
            tracing::warn!("[scan] not seen: the scan root ({})", reason);
            if reason == "policy_denied" {
                self.unbounded = Some(reason);
            } else {
                self.unbounded.get_or_insert(reason);
            }
        } else {
            tracing::warn!("[scan] not seen: {} ({})", rel_path, reason);
            self.unseen.push(UnseenPath {
                rel_path: rel_path.to_string(),
                reason,
                is_dir,
            });
        }
    }
}

/// The part of a sync its scans did not see, left alone on both sides: every
/// skipped link and unseen path, with everything under them.
///
/// A scan does not see behind a link, below its depth limit, into a directory
/// that failed to list or past metadata it could not read, so the other side's
/// files at those paths read as present on that side only. A download with
/// orphan deletes then deletes the local copies of files still on the remote,
/// an upload deletes the remote files behind a local link, and any copy may
/// write through a link into its target. The scans have the facts for none of
/// those decisions, so the run stays out of those subtrees; and when a scan
/// missed a part of the tree it cannot name, the run is refused instead.
#[derive(Debug, Default)]
pub struct ScanBound {
    links: Vec<SkippedLink>,
    unseen: Vec<UnseenPath>,
    paths: HashSet<String>,
    ancestors: HashSet<String>,
    refusal: Option<String>,
}

/// What a local path prefix is on disk, cached by [`ScanBound::for_sync`].
#[derive(Clone, Copy)]
enum LocalPrefix {
    Link,
    Present,
    Absent,
    Unreadable,
    /// A download's private stage folder (`atomic_write::is_download_staging_name`).
    Stage,
}

/// The refusal a run gets when a scan missed a part of the tree it cannot
/// name, so nothing can be bounded around it.
///
/// Phrased in one place because it has two callers: [`ScanBound::for_sync`]
/// below, and the compare command, which answers this verdict before it
/// decrypts the remote paths (the verdict does not depend on how they are
/// spelled) and would otherwise keep a second copy of the sentence, free to
/// drift from this one.
pub fn unbounded_refusal(side: &str, reason: &str) -> String {
    format!("the {side} scan did not see the whole tree ({reason})")
}

/// `rel` and every folder above it, the topmost first.
fn prefixes(rel: &str) -> impl Iterator<Item = &str> {
    rel.match_indices('/')
        .map(|(end, _)| end)
        .chain(std::iter::once(rel.len()))
        .map(move |end| &rel[..end])
}

/// The paths of one side that spell a name of `bounded`, which the scan of the
/// other side recorded, in another Unicode form. A path both sides hold as it is
/// is a pair of its own, and so is one beside the bounded spelling itself.
fn other_spellings<'a>(
    bounded: &HashSet<String>,
    mut side: impl Iterator<Item = &'a &'a str>,
    mut other: impl Iterator<Item = &'a &'a str>,
) -> Vec<String> {
    use crate::sync::nfc_path;
    if bounded.is_empty() {
        return Vec::new();
    }
    let forms: HashSet<String> = bounded.iter().map(|path| nfc_path(path)).collect();
    let spelled = |paths: &mut dyn Iterator<Item = &'a &'a str>| -> HashSet<&'a str> {
        paths
            .flat_map(|path| prefixes(path))
            // An ASCII name is its own form: a large tree is read without copies.
            .filter(|prefix| match prefix.is_ascii() {
                true => forms.contains(*prefix),
                false => forms.contains(&nfc_path(prefix)),
            })
            .collect()
    };
    let (here, there) = (spelled(&mut side), spelled(&mut other));
    let held: HashSet<String> = here
        .iter()
        .filter(|path| bounded.contains(**path))
        .map(|path| nfc_path(path))
        .collect();
    here.into_iter()
        .filter(|path| !there.contains(path) && !held.contains(&nfc_path(path)))
        .map(str::to_string)
        .collect()
}

impl ScanBound {
    /// Bound a sync by what its two scans did not see: the remote links and
    /// unseen paths, the local unseen paths, and the local links above any path
    /// only the remote holds.
    ///
    /// Local walkers skip links too, but a local link matters only where the
    /// remote holds something under it, and every such path is absent from the
    /// local entries: checking the ancestors of those paths on disk finds exactly
    /// the links that would be misread, whichever walker (or watch cycle)
    /// produced the local list. An ancestor whose metadata cannot be read, for a
    /// reason other than absence, is left out the same way.
    ///
    /// The two sides can spell one name in two Unicode forms, which the compare
    /// pairs: a path one side bounds leaves out the other side's spelling too.
    pub fn for_sync<'a>(
        local_root: &str,
        local_paths: impl IntoIterator<Item = &'a str>,
        remote_paths: impl IntoIterator<Item = &'a str>,
        local: &ScanBoundaries,
        remote: ScanBoundaries,
    ) -> Self {
        let mut bound = Self::default();
        if let Some(reason) = remote.unbounded {
            bound.refusal = Some(unbounded_refusal("remote", reason));
        } else if let Some(reason) = local.unbounded {
            bound.refusal = Some(unbounded_refusal("local", reason));
        }
        let named = |scan: &ScanBoundaries| -> HashSet<String> {
            let links = scan.links.iter().map(|link| &link.rel_path);
            links
                .chain(scan.unseen.iter().map(|path| &path.rel_path))
                .cloned()
                .collect()
        };
        let (local_named, remote_named) = (named(local), named(&remote));
        for link in remote.links {
            bound.add_link(link);
        }
        for path in remote
            .unseen
            .into_iter()
            .chain(local.unseen.iter().cloned())
        {
            bound.add_unseen(path);
        }
        let local_set: HashSet<&str> = local_paths.into_iter().collect();
        let remote_set: Vec<&str> = remote_paths.into_iter().collect();
        for path in other_spellings(&remote_named, local_set.iter(), remote_set.iter())
            .into_iter()
            .chain(other_spellings(
                &local_named,
                remote_set.iter(),
                local_set.iter(),
            ))
        {
            bound.insert_path(&path);
        }
        let root = Path::new(local_root);
        let mut on_disk: HashMap<String, LocalPrefix> = HashMap::new();
        for rel in remote_set {
            if local_set.contains(rel) || bound.covers(rel) {
                continue;
            }
            for prefix in prefixes(rel) {
                let state = match on_disk.get(prefix) {
                    Some(state) => *state,
                    None => {
                        let path = root.join(prefix);
                        let state = match std::fs::symlink_metadata(&path) {
                            Ok(meta) if meta.file_type().is_symlink() => {
                                let link_target = std::fs::read_link(&path)
                                    .ok()
                                    .map(|target| target.to_string_lossy().into_owned());
                                tracing::warn!(
                                    "[sync] skipping local symlink {} -> {}: not followed, its subtree is left out on both sides",
                                    prefix,
                                    link_target.as_deref().unwrap_or("?")
                                );
                                // What the link stands for comes from its
                                // target, which `metadata` follows, and is
                                // unknown when the target does not resolve.
                                //
                                // The comment that stood here claimed a link to
                                // a FILE could never reach this loop, because it
                                // would be listed as a file and so sit in
                                // `local_set`. That was wrong, and reproduced on
                                // a real filesystem: the local walk skips EVERY
                                // symlink (the `Ok(_) => {}` arm below), so a
                                // link to a file never enters `local_set`, the
                                // loop offers the whole path, and this arm used
                                // to record `is_dir: true` for a link pointing
                                // at a file.
                                let is_dir = std::fs::metadata(&path).ok().map(|t| t.is_dir());
                                bound.add_link(SkippedLink {
                                    rel_path: prefix.to_string(),
                                    link_target,
                                    is_dir,
                                });
                                LocalPrefix::Link
                            }
                            // A download's private stage folder: every
                            // local walk leaves it out with what it holds,
                            // so a remote entry at it or below it has no
                            // counterpart here and would read as remote
                            // only, which a mirror or a two-way sync deletes.
                            // Both sides of it stay out, as they do for a
                            // remote stage folder. A file of the same name,
                            // or a stage name on no local stage, is compared.
                            Ok(meta)
                                if meta.is_dir()
                                    && path.file_name().is_some_and(
                                        crate::providers::atomic_write::is_download_staging_name,
                                    ) =>
                            {
                                bound.add_unseen(UnseenPath {
                                    rel_path: prefix.to_string(),
                                    reason: "download_stage",
                                    is_dir: Some(true),
                                });
                                LocalPrefix::Stage
                            }
                            Ok(_) => LocalPrefix::Present,
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::NotFound
                                        | std::io::ErrorKind::NotADirectory
                                ) =>
                            {
                                LocalPrefix::Absent
                            }
                            Err(error) => {
                                tracing::warn!(
                                    "[sync] cannot read local {}: {}; its subtree is left out on both sides",
                                    prefix,
                                    error
                                );
                                bound.add_unseen(UnseenPath {
                                    rel_path: prefix.to_string(),
                                    reason: "unreadable",
                                    // Same as the link above: a prefix with
                                    // remote entries under it is a directory
                                    // position, and the leaf case cannot reach
                                    // here for the same reason.
                                    is_dir: Some(true),
                                });
                                LocalPrefix::Unreadable
                            }
                        };
                        on_disk.insert(prefix.to_string(), state);
                        state
                    }
                };
                if !matches!(state, LocalPrefix::Present) {
                    break;
                }
            }
        }
        bound
    }

    /// [`ScanBound::for_sync`] over the entries of a sync scan, applied to them:
    /// every entry the bound covers is dropped on both sides.
    pub fn apply(
        local_root: &str,
        locals: &mut Vec<LocalEntry>,
        remotes: &mut Vec<RemoteEntry>,
        local: &ScanBoundaries,
        remote: ScanBoundaries,
    ) -> Self {
        let bound = Self::for_sync(
            local_root,
            locals.iter().map(|entry| entry.rel_path.as_str()),
            remotes.iter().map(|entry| entry.rel_path.as_str()),
            local,
            remote,
        );
        if !bound.is_empty() {
            locals.retain(|entry| !bound.covers(&entry.rel_path));
            remotes.retain(|entry| !bound.covers(&entry.rel_path));
        }
        bound
    }

    /// Whether `rel` is a bounded path or sits under one.
    pub fn covers(&self, rel: &str) -> bool {
        if self.paths.is_empty() {
            return false;
        }
        self.paths.contains(rel)
            || rel
                .match_indices('/')
                .any(|(end, _)| self.paths.contains(&rel[..end]))
    }

    /// Whether a bounded path sits under the directory `rel`: such a directory
    /// cannot be copied or deleted as a whole without reaching into the bound.
    pub fn holds_bounded_paths(&self, rel: &str) -> bool {
        self.ancestors.contains(rel)
    }

    /// Nothing bounds the run.
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Why the run must not be planned at all: a scan missed a part of the tree
    /// it cannot name.
    pub fn refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    /// The links the bound was built from, remote first, in the order found.
    pub fn links(&self) -> &[SkippedLink] {
        &self.links
    }

    /// The unseen paths that bound the run, remote first.
    pub fn unseen(&self) -> &[UnseenPath] {
        &self.unseen
    }

    /// Every link a run names: the links the bound left out, then the local
    /// links a walk skipped that nothing on the remote sits under.
    pub fn reported_links(&self, local: &ScanBoundaries) -> Vec<SkippedLink> {
        let mut links = self.links.clone();
        links.extend(
            local
                .links
                .iter()
                .filter(|link| !self.paths.contains(&link.rel_path))
                .cloned(),
        );
        links
    }

    /// What the user is told was not synced: every link and every path a scan
    /// could not read, once, sorted, with whether it stands for a directory.
    /// `local` is the walk of the local side, whose links nothing on the remote
    /// sits under bound nothing and are named here all the same. What sits
    /// under a named path is not repeated. A download's stage folder is ours,
    /// not the user's, and is not named.
    pub fn left_out(&self, local: &ScanBoundaries) -> Vec<(String, Option<bool>)> {
        let mut paths: Vec<(String, Option<bool>)> = self
            .links
            .iter()
            .map(|link| (link.rel_path.clone(), link.is_dir))
            .chain(
                self.unseen
                    .iter()
                    .filter(|path| path.reason != "download_stage")
                    .map(|path| (path.rel_path.clone(), path.is_dir)),
            )
            .chain(
                local
                    .links
                    .iter()
                    .filter(|link| !self.covers(&link.rel_path))
                    .map(|link| (link.rel_path.clone(), link.is_dir)),
            )
            .collect();
        paths.sort();
        paths.dedup_by(|a, b| a.0 == b.0);
        // A folder named by one side can hold a path named by the other.
        let named: HashSet<String> = paths.iter().map(|(path, _)| path.clone()).collect();
        paths.retain(|(path, _)| {
            !path
                .match_indices('/')
                .any(|(end, _)| named.contains(&path[..end]))
        });
        paths
    }

    fn add_link(&mut self, link: SkippedLink) {
        if self.insert_path(&link.rel_path) {
            self.links.push(link);
        }
    }

    fn add_unseen(&mut self, path: UnseenPath) {
        if self.insert_path(&path.rel_path) {
            self.unseen.push(path);
        }
    }

    fn insert_path(&mut self, rel: &str) -> bool {
        if !self.paths.insert(rel.to_string()) {
            return false;
        }
        for (end, _) in rel.match_indices('/') {
            self.ancestors.insert(rel[..end].to_string());
        }
        true
    }
}

/// Walk the local directory tree and return files matching the filter; see
/// [`scan_local_tree_checked`] for what the walk could not see.
pub fn scan_local_tree(root: &str, opts: &ScanOptions) -> Vec<LocalEntry> {
    scan_local_tree_checked(root, opts).0
}

/// Like [`scan_local_tree`] but also reports [`ScanCompleteness`] so an
/// orphan-delete caller can refuse to delete off an incomplete scan.
/// CLAUDE-AV-B3-01.
///
/// The third element names what the walk did not see: the symlinks to
/// directories it did not follow (reported only: whether a sync leaves a path
/// alone is [`ScanBound`]'s decision), the directories at the depth limit, and
/// the entries it could not read.
pub fn scan_local_tree_checked(
    root: &str,
    opts: &ScanOptions,
) -> (Vec<LocalEntry>, ScanCompleteness, ScanBoundaries) {
    let excludes = opts.excludes_or_everything();
    if excludes.excludes_everything() {
        let completeness = ScanCompleteness {
            truncated: true,
            ..Default::default()
        };
        let boundaries = ScanBoundaries {
            unbounded: Some("invalid_exclude"),
            ..Default::default()
        };
        return (Vec::new(), completeness, boundaries);
    }
    let cap = opts.max_entries.unwrap_or(MAX_SCAN_ENTRIES);
    let depth = opts.max_depth.unwrap_or(DEFAULT_SCAN_DEPTH);
    let relative_of = |path: &Path| {
        crate::sync::normalize_relative_key(
            &path.strip_prefix(root).unwrap_or(path).to_string_lossy(),
        )
    };

    let mut entries = Vec::new();
    let mut completeness = ScanCompleteness::default();
    let mut boundaries = ScanBoundaries::default();
    if opts
        .local_access
        .as_deref()
        .is_some_and(|scope| scope.validate_root(Path::new(root)).is_err())
    {
        boundaries.unbounded = Some("policy_denied");
        return (entries, completeness, boundaries);
    }
    let mut walk = walkdir::WalkDir::new(root)
        .follow_links(false)
        .max_depth(depth)
        .into_iter();
    while let Some(result) = walk.next() {
        let walk_entry = match result {
            Ok(e) => e,
            Err(error) => {
                if opts.local_access.is_some()
                    && error.path().is_some_and(|path| path.to_str().is_none())
                {
                    boundaries.unbounded = Some("policy_denied");
                }
                // A directory we could not read (the root itself when the mount
                // is gone, or any subtree) makes the scan incomplete: files
                // under it are invisible. Count it so delete propagation can
                // refuse, and bound it so no copy reaches into it: at the root,
                // or on an error that names no path, that is the whole tree. A
                // root that does not exist is counted and marked missing instead
                // (see `ScanBoundaries::root_missing`). CLAUDE-AV-B3-01.
                completeness.list_errors += 1;
                let root_is_absent = error.depth() == 0
                    && error.io_error().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        )
                    });
                if root_is_absent {
                    boundaries.root_missing = true;
                } else {
                    match error.path() {
                        Some(path) => record_unseen(
                            &mut boundaries,
                            &mut completeness,
                            &relative_of(path),
                            "unreadable",
                            // Unknown, not a directory. This arm is reached for
                            // a failed listing, where the path IS a directory,
                            // but also for a `DirEntry` that could not be built:
                            // on a filesystem that needs a stat to type a child,
                            // that child can be a file. One arm, two shapes, so
                            // the type is not certified here.
                            None,
                            cap.saturating_sub(entries.len()),
                        ),
                        None => {
                            boundaries.unbounded.get_or_insert("unreadable");
                        }
                    }
                }
                continue;
            }
        };
        if walk_entry.depth() > 0
            && (excludes.is_excluded(&relative_of(walk_entry.path()))
                || (walk_entry.file_type().is_dir()
                    && crate::providers::atomic_write::is_download_staging_name(
                        walk_entry.file_name(),
                    )))
        {
            if walk_entry.file_type().is_dir() {
                walk.skip_current_dir();
                let relative = relative_of(walk_entry.path());
                if opts.may_name(&relative) {
                    boundaries.note_saved_versions(&excludes, &relative, true);
                }
            }
            continue;
        }
        if let Some(scope) = opts.local_access.as_deref() {
            let relative = walk_entry
                .path()
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str);
            let refusal = match relative {
                Some("") => None,
                Some(rel) => scope.validate_relative(rel).err(),
                None => Some(super::access::AccessRefusal {
                    rel_path: String::new(),
                }),
            };
            if let Some(refused) = refusal {
                record_unseen(
                    &mut boundaries,
                    &mut completeness,
                    &refused.rel_path,
                    "policy_denied",
                    None,
                    cap.saturating_sub(entries.len()),
                );
                if walk_entry.file_type().is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
        }
        if entries.len() + boundaries.len() >= cap {
            completeness.truncated = true;
            boundaries.unbounded.get_or_insert("entry_cap");
            break;
        }
        if walk_entry.path_is_symlink() && walk_entry.depth() > 0 {
            // Not followed. A link to a directory is named, so the run can say
            // which subtree it did not load; a link to a file is passed over.
            match std::fs::metadata(walk_entry.path()) {
                Ok(target) if target.is_dir() => {
                    let rel_path = relative_of(walk_entry.path());
                    let link_target = std::fs::read_link(walk_entry.path())
                        .ok()
                        .map(|target| target.to_string_lossy().into_owned());
                    tracing::warn!(
                        "[scan_local_tree] skipping symlink {} -> {}: not followed",
                        rel_path,
                        link_target.as_deref().unwrap_or("?")
                    );
                    boundaries.links.push(SkippedLink {
                        rel_path,
                        link_target,
                        // Only a link to a directory is recorded here: the arm
                        // above matched on the target being one, so this is the
                        // one place where the type is certain.
                        is_dir: Some(true),
                    });
                }
                Ok(_) => {}
                // A dangling link points at nothing to load.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    // Listed but not resolved: it sits in a directory that can
                    // be read and not traversed, so what it points at is unknown.
                    completeness.list_errors += 1;
                    record_unseen(
                        &mut boundaries,
                        &mut completeness,
                        &relative_of(walk_entry.path()),
                        "unreadable",
                        // The link did not resolve, so the walk does not know
                        // what it stands for. Not "a file": a consumer that
                        // needs the type has to refuse this path rather than
                        // assume one.
                        None,
                        cap.saturating_sub(entries.len()),
                    );
                }
            }
            continue;
        }
        if walk_entry.depth() == depth && walk_entry.file_type().is_dir() {
            // Listed at the depth limit and not descended into: what it holds is
            // unknown, like the contents of a directory that failed to list.
            completeness.truncated = true;
            record_unseen(
                &mut boundaries,
                &mut completeness,
                &relative_of(walk_entry.path()),
                "depth_limit",
                // The arm above matched on the entry being a directory.
                Some(true),
                cap.saturating_sub(entries.len()),
            );
            continue;
        }
        if !walk_entry.file_type().is_file() {
            continue;
        }
        let relative = relative_of(walk_entry.path());
        if relative.is_empty() {
            continue;
        }
        let fname = walk_entry.file_name().to_string_lossy().into_owned();
        if opts.skip_filenames.iter().any(|n| n == &fname) {
            continue;
        }
        if excludes.is_excluded(&relative) {
            continue;
        }
        if let Some(ref set) = opts.files_from {
            if !set.contains(relative.as_str()) {
                continue;
            }
        }

        let meta = match walk_entry.metadata() {
            Ok(meta) => Some(meta),
            Err(_) => {
                // Listed but not stat'ed: a file inside a directory that can be
                // read and not traversed (0400) keeps the type its directory
                // entry reports while every stat fails. Its size and mtime were
                // never seen, so the scan is incomplete; the entry stays, so it
                // does not read as absent, and its path is bounded, so nothing is
                // copied over it on the strength of a size it never had.
                completeness.list_errors += 1;
                record_unseen(
                    &mut boundaries,
                    &mut completeness,
                    &relative,
                    "unreadable",
                    // Every stat failed, and the directory entry still reports
                    // the type, which is the whole point of the case above.
                    Some(walk_entry.file_type().is_dir()),
                    cap.saturating_sub(entries.len()),
                );
                None
            }
        };
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta.and_then(|m| {
            m.modified().ok().map(|t| {
                let dt: chrono::DateTime<chrono::Utc> = t.into();
                dt.format("%Y-%m-%dT%H:%M:%S").to_string()
            })
        });

        let sha256 = if opts.compute_checksum {
            compute_sha256(walk_entry.path()).ok()
        } else {
            None
        };

        entries.push(LocalEntry {
            rel_path: relative,
            size,
            mtime,
            sha256,
        });
    }
    (entries, completeness, boundaries)
}

/// Recursively list the remote tree rooted at `remote_root`. Uses the
/// C1/C2-safe canonicalization: relative paths are built from the accumulated
/// `rel_prefix` + `entry.name`, never by stripping the provider-returned
/// absolute path (which varies by backend).
pub async fn scan_remote_tree(
    provider: &mut Box<dyn StorageProvider>,
    remote_root: &str,
    opts: &ScanOptions,
) -> Vec<RemoteEntry> {
    scan_remote_tree_checked(provider, remote_root, opts)
        .await
        .0
}

/// Directories listed at once when [`ScanOptions::checkers`] is `None`.
pub const DEFAULT_SCAN_CHECKERS: usize = 8;

/// Like [`scan_remote_tree`] but also reports [`ScanCompleteness`]. A failed
/// directory listing is COUNTED (not swallowed into a silently-empty tree) and
/// cap truncation is flagged, so an orphan-delete caller can refuse to mirror a
/// "missing" file that is really just un-listed. CLAUDE-AV-B3-01.
///
/// This is the walker of the sync core, the DAG sync, the MCP tools and the
/// CLI. It runs on the provider's list pool: a provider that lists on
/// independent clones lists up to `checkers` directories at once on warm
/// workers, a single-session provider walks one directory at a time. It used
/// to be a second, serial walker next to the pooled one the GUI scan used,
/// which is why a `sync` over 5000 files on SFTP spent three times longer than
/// rclone in the scan alone. The caller's provider is parked behind a
/// fail-closed placeholder while the pool owns it and handed back before this
/// returns.
///
/// The third element names what the walk skipped or could not see; see
/// [`ScanBound`] for what a sync does with it.
pub async fn scan_remote_tree_checked(
    provider: &mut Box<dyn StorageProvider>,
    remote_root: &str,
    opts: &ScanOptions,
) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
    let parked: Box<dyn StorageProvider> =
        Box::new(crate::crypt_overlay_provider::DetachedProvider);
    let real = std::mem::replace(provider, parked);
    let holder: Arc<Mutex<Option<Box<dyn StorageProvider>>>> = Arc::new(Mutex::new(Some(real)));
    let checkers = opts.checkers.unwrap_or(DEFAULT_SCAN_CHECKERS).max(1);
    let list_model =
        crate::provider_transfer_executor::resolve_provider_list_session_model(&holder, checkers)
            .await;
    let out = scan_remote_tree_with_provider_lock_checked(
        Arc::clone(&holder),
        remote_root,
        opts,
        &list_model,
        None,
        None,
    )
    .await;
    *provider = holder
        .lock()
        .await
        .take()
        .expect("the pool scanner hands the provider back");
    out
}

/// Scan a remote tree through the GUI provider holder, consuming explicit
/// checker/list leases. Clone-backed providers can list independent directories
/// concurrently; locked legacy providers keep the old one-list-at-a-time path.
/// Also reports [`ScanCompleteness`], so a caller that turns "absent from this
/// listing" into a delete can refuse to act on a tree it did not fully see.
/// CLAUDE-AV-B3-13: every branch below used to drop its listing failures to an
/// `eprintln!` and answer with a plain `Vec`, which is indistinguishable from a
/// tree that really is missing those files.
pub async fn scan_remote_tree_with_provider_lock_checked(
    provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    remote_root: &str,
    opts: &ScanOptions,
    list_model: &ProviderListSessionModel,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    observer: Option<&dyn DagObserver>,
) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
    scan_remote_tree_inventory_internal(
        provider,
        remote_root,
        opts,
        list_model,
        cancel,
        observer,
        None,
    )
    .await
}

/// The same guarded walk with a bounded directory inventory for GUI Compare.
pub async fn scan_remote_inventory_with_provider_lock_checked(
    provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    remote_root: &str,
    opts: &ScanOptions,
    list_model: &ProviderListSessionModel,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    observer: Option<&dyn DagObserver>,
) -> RemoteScanInventory {
    let mut directories = Vec::new();
    let (files, completeness, boundaries) = scan_remote_tree_inventory_internal(
        provider,
        remote_root,
        opts,
        list_model,
        cancel,
        observer,
        Some(&mut directories),
    )
    .await;
    RemoteScanInventory {
        files,
        directories,
        completeness,
        boundaries,
    }
}

#[allow(clippy::too_many_arguments)]
async fn scan_remote_tree_inventory_internal(
    provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    remote_root: &str,
    opts: &ScanOptions,
    list_model: &ProviderListSessionModel,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    observer: Option<&dyn DagObserver>,
    mut directory_rows: Option<&mut Vec<RemoteDirectoryEntry>>,
) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
    if opts
        .local_access
        .as_deref()
        .is_some_and(|scope| scope.validate_relative("").is_err())
    {
        return (
            Vec::new(),
            ScanCompleteness::default(),
            ScanBoundaries {
                unbounded: Some("policy_denied"),
                ..Default::default()
            },
        );
    }
    // Compiled once for the whole walk; every directory reads this one.
    let excludes = opts.excludes_or_everything();
    if excludes.excludes_everything() {
        // An invalid exclude list: nothing is listed, and the scan says it did
        // not see the tree, so an orphan delete refuses instead of trusting it.
        // Checked here, before the fast path and the locked or pooled walk, so
        // every branch answers the same way.
        let completeness = ScanCompleteness {
            truncated: true,
            ..Default::default()
        };
        let boundaries = ScanBoundaries {
            unbounded: Some("invalid_exclude"),
            ..Default::default()
        };
        return (Vec::new(), completeness, boundaries);
    }
    let mut completeness = ScanCompleteness::default();

    // GAP-9f: provider-native single-shot recursive listing fast-path,
    // tried once before either BFS branch (clone-pool or locked). S3's flat
    // ListObjectsV2 returns the whole subtree in one paginated call.
    // Skipped when checksums are requested or the scan is already cancelled.
    if uses_recursive_fastpath(opts, &cancel) {
        let mut left_out = ScanBoundaries::default();
        let fast = {
            let mut guard = provider.lock().await;
            match guard.as_mut() {
                Some(p) => {
                    try_recursive_fastpath(
                        p,
                        remote_root,
                        opts,
                        directory_rows.as_deref_mut(),
                        &mut left_out,
                    )
                    .await
                }
                None => None,
            }
        };
        if let Some((results, links, unseen, raw_truncated)) = fast {
            if let Some(obs) = observer {
                obs.on_scan_progress(results.len(), 0);
                obs.on_scan_totals(
                    results.len(),
                    directory_rows.as_ref().map_or(0, |rows| rows.len()),
                    results
                        .iter()
                        .fold(0u64, |sum, row| sum.saturating_add(row.size)),
                );
            }
            let (results, completeness, mut boundaries) =
                fastpath_scan(results, links, unseen, raw_truncated, opts, &cancel);
            boundaries.saved_versions = left_out.saved_versions;
            return (results, completeness, boundaries);
        }
        // An unusable flat listing must not leave rows in the BFS inventory.
        if let Some(rows) = directory_rows.as_deref_mut() {
            rows.clear();
        }
    }

    if !list_model.is_clone_pool() {
        return scan_remote_tree_locked(
            provider,
            remote_root,
            opts,
            &excludes,
            list_model,
            cancel,
            observer,
            directory_rows,
        )
        .await;
    }
    let excludes = Arc::new(excludes);

    let cap = opts.max_entries.unwrap_or(MAX_SCAN_ENTRIES);
    let depth = opts.max_depth.unwrap_or(DEFAULT_SCAN_DEPTH);
    let max_workers = list_model.max_leases().max(1);
    let resource_manager = Arc::new(TransferResourceManager::new(TransferBudget {
        checker_slots: max_workers as u16,
        ..TransferBudget::from_file_slots(1)
    }));
    let session_pool = Arc::new(list_model.session_pool("provider-list"));
    // Warm scan workers: a clone that finished a directory cleanly and opted
    // into reuse is parked here and picked up by the next task, so a
    // connection-backed worker (SFTP) dials once per lease, not once per
    // directory. HTTP clones do not opt in and keep their per-directory clone.
    let warm_workers = WarmScanWorkers::default();
    let want_remote_checksum = {
        let provider_lock = provider.lock().await;
        opts.compute_remote_checksum
            && provider_lock
                .as_ref()
                .map(|provider| provider.supports_checksum())
                .unwrap_or(false)
    };

    let mut results = Vec::new();
    let mut files_seen = 0usize;
    let mut boundaries = ScanBoundaries::default();
    // Running totals for `DagObserver::on_scan_totals`: the directories the
    // listings named and the bytes of the files kept.
    let mut dirs_seen = 0usize;
    let mut bytes_seen = 0u64;
    let mut queue = VecDeque::from([RemoteScanDir {
        abs_dir: remote_root.to_string(),
        rel_prefix: String::new(),
        depth: 0,
    }]);
    let mut scope = WalkScope::new(remote_root);
    let mut placed = HashMap::new();
    let mut join_set = JoinSet::new();
    let mut in_flight = 0usize;
    // Back-dated by one interval, so the first listing to land is reported at
    // once instead of after the throttle.
    let mut last_progress = std::time::Instant::now()
        .checked_sub(SCAN_PROGRESS_INTERVAL)
        .unwrap_or_else(std::time::Instant::now);

    let count_dirs = opts.count_dirs_against_cap || directory_rows.is_some();
    while (!queue.is_empty() || in_flight > 0)
        && cap_spent(files_seen, boundaries.len(), dirs_seen, count_dirs) < cap
    {
        if scan_cancelled(&cancel) {
            record_cancelled(&mut completeness, &mut boundaries);
            break;
        }
        while in_flight < max_workers {
            if scan_cancelled(&cancel) {
                record_cancelled(&mut completeness, &mut boundaries);
                break;
            }
            let Some(dir) = queue.pop_front() else {
                break;
            };
            if dir.depth >= depth {
                // CLAUDE-AV-B3-13: everything under this directory is below the
                // depth limit and therefore invisible to the scan.
                completeness.truncated = true;
                record_unseen(
                    &mut boundaries,
                    &mut completeness,
                    &dir.rel_prefix,
                    "depth_limit",
                    // A queued walk entry is a directory the walk meant to list.
                    Some(true),
                    cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                );
                continue;
            }
            spawn_remote_scan_task(
                &mut join_set,
                provider.clone(),
                resource_manager.clone(),
                session_pool.clone(),
                warm_workers.clone(),
                dir,
                opts.clone(),
                Arc::clone(&excludes),
                want_remote_checksum,
                cancel.clone(),
                cap.saturating_sub(cap_spent(
                    files_seen,
                    boundaries.len(),
                    dirs_seen,
                    count_dirs,
                )),
            );
            in_flight += 1;
        }

        if in_flight == 0 {
            break;
        }

        match join_set.join_next().await {
            Some(Ok(Ok(batch))) => {
                in_flight = in_flight.saturating_sub(1);
                if batch.cancelled {
                    // The listing stopped part way, and the loop may have no
                    // iteration left to see the flag in.
                    record_cancelled(&mut completeness, &mut boundaries);
                }
                // A row left out reads downstream as a deleted file.
                completeness.list_errors += usize::from(batch.gaps);
                for folder in &batch.saved_versions {
                    boundaries.add_saved_versions(folder);
                }
                absorb_skipped_links(
                    &mut boundaries,
                    &mut completeness,
                    batch.skipped_links,
                    batch.links_over_budget,
                    cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                );
                if batch.policy_denied_over_budget {
                    completeness.truncated = true;
                    boundaries.unbounded = Some("policy_denied");
                }
                for denied in batch.policy_denied {
                    record_unseen(
                        &mut boundaries,
                        &mut completeness,
                        &denied.rel_path,
                        "policy_denied",
                        None,
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    );
                }
                for path in batch.doubled {
                    record_unseen(
                        &mut boundaries,
                        &mut completeness,
                        &path.rel_path,
                        path.reason,
                        path.is_dir,
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    );
                }
                for file in batch.files {
                    if cap_spent(files_seen, boundaries.len(), dirs_seen, count_dirs) >= cap {
                        completeness.truncated = true;
                        break;
                    }
                    bytes_seen = bytes_seen.saturating_add(file.size);
                    files_seen += 1;
                    if !opts.remote_totals_only {
                        results.push(file);
                    }
                }
                learn_root_spellings(&mut scope, &batch.root_spellings);
                for dir in batch.dirs {
                    if cap_spent(files_seen, boundaries.len(), dirs_seen, count_dirs) >= cap {
                        // Dropping a queued directory drops its whole subtree.
                        completeness.truncated = true;
                        break;
                    }
                    if !admit_scan_dir(
                        &mut scope,
                        &mut placed,
                        &batch.listed_dir,
                        &dir,
                        &mut boundaries,
                        &mut completeness,
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    ) {
                        continue;
                    }
                    dirs_seen += 1;
                    if let Some(rows) = directory_rows.as_deref_mut() {
                        rows.push(RemoteDirectoryEntry {
                            rel_path: dir.rel_prefix.clone(),
                        });
                    }
                    queue.push_back(dir);
                }
            }
            Some(Ok(Err(failure))) => {
                in_flight = in_flight.saturating_sub(1);
                // CLAUDE-AV-B3-13: this directory did not list. Its files are
                // simply absent from `results`, which reads exactly like a
                // deletion downstream, so count it instead of only warning, and
                // bound it so no copy reaches into what it might hold.
                completeness.list_errors += 1;
                note_listing_failure(&mut boundaries, &failure);
                if failure.root_absent {
                    boundaries.root_missing = true;
                } else {
                    record_unseen(
                        &mut boundaries,
                        &mut completeness,
                        &failure.rel_prefix,
                        "list_error",
                        // Only a directory is listed, so only a directory can
                        // fail to list.
                        Some(true),
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    );
                }
                if let Some(line) = listing_failure_line(&failure) {
                    eprintln!("{line}");
                }
            }
            Some(Err(error)) => {
                in_flight = in_flight.saturating_sub(1);
                completeness.list_errors += 1;
                // The task that failed took the name of its directory with it.
                boundaries.unbounded.get_or_insert("scan_task_failed");
                eprintln!("[scan_remote_tree] warning: scan task failed: {}", error);
            }
            None => break,
        }

        if let Some(obs) = observer {
            if last_progress.elapsed() >= SCAN_PROGRESS_INTERVAL {
                obs.on_scan_progress(files_seen, in_flight);
                obs.on_scan_totals(files_seen, dirs_seen, bytes_seen);
                last_progress = std::time::Instant::now();
            }
        }
    }

    // The loop also exits when the cap is hit, which is a truncated tree whose
    // missing part has no name.
    if cap_spent(files_seen, boundaries.len(), dirs_seen, count_dirs) >= cap {
        completeness.truncated = true;
        boundaries.unbounded.get_or_insert("entry_cap");
    }
    // A cancel raised during the last listings has no loop iteration left to be
    // seen in.
    if scan_cancelled(&cancel) {
        record_cancelled(&mut completeness, &mut boundaries);
    }

    if let Some(obs) = observer {
        obs.on_scan_progress(files_seen, 0);
        obs.on_scan_totals(files_seen, dirs_seen, bytes_seen);
    }
    (results, completeness, boundaries)
}

#[allow(clippy::too_many_arguments)]
async fn scan_remote_tree_locked(
    provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    remote_root: &str,
    opts: &ScanOptions,
    excludes: &crate::sync_exclude::ExcludeMatcher,
    list_model: &ProviderListSessionModel,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    observer: Option<&dyn DagObserver>,
    mut directory_rows: Option<&mut Vec<RemoteDirectoryEntry>>,
) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
    let count_dirs = opts.count_dirs_against_cap || directory_rows.is_some();
    let cap = opts.max_entries.unwrap_or(MAX_SCAN_ENTRIES);
    let depth = opts.max_depth.unwrap_or(DEFAULT_SCAN_DEPTH);
    let want_remote_checksum = {
        let provider_lock = provider.lock().await;
        opts.compute_remote_checksum
            && provider_lock
                .as_ref()
                .map(|provider| provider.supports_checksum())
                .unwrap_or(false)
    };

    let mut results = Vec::new();
    let mut files_seen = 0usize;
    let mut boundaries = ScanBoundaries::default();
    let mut completeness = ScanCompleteness::default();
    // Running totals for `DagObserver::on_scan_totals`, as on the pooled walk.
    let mut dirs_seen = 0usize;
    let mut bytes_seen = 0u64;
    let resource_manager = TransferResourceManager::new(TransferBudget {
        checker_slots: 1,
        ..TransferBudget::from_file_slots(1)
    });
    let session_pool = list_model.session_pool("provider-list");
    let mut queue = VecDeque::from([RemoteScanDir {
        abs_dir: remote_root.to_string(),
        rel_prefix: String::new(),
        depth: 0,
    }]);
    let mut scope = WalkScope::new(remote_root);
    let mut placed = HashMap::new();
    while let Some(dir) = queue.pop_front() {
        if scan_cancelled(&cancel) {
            record_cancelled(&mut completeness, &mut boundaries);
            break;
        }
        // CLAUDE-AV-B3-13: both of these skip a directory we were asked to walk,
        // so the tree we report is smaller than the tree that exists. The cap
        // comes first: a directory at the depth limit is still recorded, and a
        // full scan has no room left to record it in.
        if cap_spent(files_seen, boundaries.len(), dirs_seen, count_dirs) >= cap {
            completeness.truncated = true;
            boundaries.unbounded.get_or_insert("entry_cap");
            break;
        }
        if dir.depth >= depth {
            completeness.truncated = true;
            record_unseen(
                &mut boundaries,
                &mut completeness,
                &dir.rel_prefix,
                "depth_limit",
                // A queued entry is a directory the walk meant to list.
                Some(true),
                cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
            );
            continue;
        }

        // CLAUDE-AV-B3-13: each of the three aborts below abandons the queue
        // mid-walk. They used to leave only a stderr warning behind; what they
        // abandon has no single name, so no run can be bounded around it.
        let Ok(_checker_lease) = resource_manager.acquire(ResourceRequest::checker()).await else {
            eprintln!("[scan_remote_tree] warning: failed to acquire checker slot");
            completeness.truncated = true;
            boundaries.unbounded.get_or_insert("scan_session_lost");
            break;
        };
        let Ok(session_lease) = session_pool.acquire().await else {
            eprintln!("[scan_remote_tree] warning: failed to acquire list lease");
            completeness.truncated = true;
            boundaries.unbounded.get_or_insert("scan_session_lost");
            break;
        };
        let link_budget = cap.saturating_sub(cap_spent(
            files_seen,
            boundaries.len(),
            dirs_seen,
            count_dirs,
        ));
        let batch = {
            let mut provider_lock = provider.lock().await;
            let Some(provider) = provider_lock.as_mut() else {
                eprintln!("[scan_remote_tree] warning: provider disconnected");
                completeness.truncated = true;
                boundaries.unbounded.get_or_insert("scan_session_lost");
                break;
            };
            scan_remote_dir(
                provider,
                &dir,
                opts,
                excludes,
                want_remote_checksum,
                &cancel,
                link_budget,
            )
            .await
        };
        drop(session_lease);

        match batch {
            Ok(batch) => {
                if batch.cancelled {
                    record_cancelled(&mut completeness, &mut boundaries);
                }
                // A row left out reads downstream as a deleted file.
                completeness.list_errors += usize::from(batch.gaps);
                for folder in &batch.saved_versions {
                    boundaries.add_saved_versions(folder);
                }
                absorb_skipped_links(
                    &mut boundaries,
                    &mut completeness,
                    batch.skipped_links,
                    batch.links_over_budget,
                    cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                );
                if batch.policy_denied_over_budget {
                    completeness.truncated = true;
                    boundaries.unbounded = Some("policy_denied");
                }
                for denied in batch.policy_denied {
                    record_unseen(
                        &mut boundaries,
                        &mut completeness,
                        &denied.rel_path,
                        "policy_denied",
                        None,
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    );
                }
                for path in batch.doubled {
                    record_unseen(
                        &mut boundaries,
                        &mut completeness,
                        &path.rel_path,
                        path.reason,
                        path.is_dir,
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    );
                }
                for file in batch.files {
                    if cap_spent(files_seen, boundaries.len(), dirs_seen, count_dirs) >= cap {
                        completeness.truncated = true;
                        boundaries.unbounded.get_or_insert("entry_cap");
                        break;
                    }
                    bytes_seen = bytes_seen.saturating_add(file.size);
                    files_seen += 1;
                    if !opts.remote_totals_only {
                        results.push(file);
                    }
                }
                learn_root_spellings(&mut scope, &batch.root_spellings);
                for dir in batch.dirs {
                    if count_dirs && cap_spent(files_seen, boundaries.len(), dirs_seen, true) >= cap
                    {
                        // Dropping a queued directory drops its whole subtree.
                        completeness.truncated = true;
                        boundaries.unbounded.get_or_insert("entry_cap");
                        break;
                    }
                    if !admit_scan_dir(
                        &mut scope,
                        &mut placed,
                        &batch.listed_dir,
                        &dir,
                        &mut boundaries,
                        &mut completeness,
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    ) {
                        continue;
                    }
                    dirs_seen += 1;
                    if let Some(rows) = directory_rows.as_deref_mut() {
                        rows.push(RemoteDirectoryEntry {
                            rel_path: dir.rel_prefix.clone(),
                        });
                    }
                    queue.push_back(dir);
                }
            }
            Err(failure) => {
                // CLAUDE-AV-B3-13: an unlisted directory hides every file under
                // it, which downstream reads as "these files were deleted".
                completeness.list_errors += 1;
                note_listing_failure(&mut boundaries, &failure);
                if failure.root_absent {
                    boundaries.root_missing = true;
                } else {
                    record_unseen(
                        &mut boundaries,
                        &mut completeness,
                        &failure.rel_prefix,
                        "list_error",
                        // Only a directory is listed, so only a directory can
                        // fail to list.
                        Some(true),
                        cap.saturating_sub(cap_spent(files_seen, 0, dirs_seen, count_dirs)),
                    );
                }
                if let Some(line) = listing_failure_line(&failure) {
                    eprintln!("{line}");
                }
            }
        }

        // One list at a time: emit per directory, matching the cadence the
        // pre-clone-pool path produced (no throttle needed here).
        if let Some(obs) = observer {
            obs.on_scan_progress(files_seen, usize::from(!queue.is_empty()));
            obs.on_scan_totals(files_seen, dirs_seen, bytes_seen);
        }
    }

    // A cancel raised during the last listing has no loop iteration left to be
    // seen in.
    if scan_cancelled(&cancel) {
        record_cancelled(&mut completeness, &mut boundaries);
    }
    if let Some(obs) = observer {
        obs.on_scan_progress(files_seen, 0);
        obs.on_scan_totals(files_seen, dirs_seen, bytes_seen);
    }
    (results, completeness, boundaries)
}

/// What a walk has spent of its entry cap: the files kept and the paths named
/// as boundaries, plus the directories queued when the caller counts them
/// ([`ScanOptions::count_dirs_against_cap`]).
fn cap_spent(kept: usize, boundaries: usize, dirs_queued: usize, count_dirs: bool) -> usize {
    kept + boundaries + if count_dirs { dirs_queued } else { 0 }
}

/// Mark a scan cancelled: it stopped at no particular directory, so nothing it
/// missed has a name. CLAUDE-AV-B3-13.
fn record_cancelled(completeness: &mut ScanCompleteness, boundaries: &mut ScanBoundaries) {
    completeness.truncated = true;
    boundaries.unbounded.get_or_insert("cancelled");
}

/// Record a batch's skipped links within the room the entry cap leaves them: a
/// directory holding many links must not grow the list without bound, and links
/// that no longer fit, or that the listing already dropped past its budget, make
/// the scan truncated, with a gap it cannot name.
fn absorb_skipped_links(
    boundaries: &mut ScanBoundaries,
    completeness: &mut ScanCompleteness,
    links: Vec<SkippedLink>,
    over_budget: bool,
    room: usize,
) {
    let room = room.saturating_sub(boundaries.len());
    if over_budget || links.len() > room {
        completeness.truncated = true;
        boundaries.unbounded.get_or_insert("entry_cap");
    }
    boundaries.links.extend(links.into_iter().take(room));
}

/// Record a path a walk did not see within the room the entry cap leaves (the
/// cap less the entries kept): a gap that no longer fits cannot be named, so the
/// scan is truncated and unbounded instead. The root takes no room, since a root
/// the scan did not see is unbounded whatever the cap. A policy refusal must
/// remain identifiable even when a prior generic failure exhausted the budget.
fn record_unseen(
    boundaries: &mut ScanBoundaries,
    completeness: &mut ScanCompleteness,
    rel_path: &str,
    reason: &'static str,
    is_dir: Option<bool>,
    room: usize,
) {
    if !rel_path.is_empty() && boundaries.len() >= room {
        completeness.truncated = true;
        if reason == "policy_denied" {
            boundaries.unbounded = Some(reason);
        } else {
            boundaries.unbounded.get_or_insert("entry_cap");
        }
    } else {
        boundaries.unseen(rel_path, reason, is_dir);
    }
}

/// Adopt the spellings of the scan root its own listing named (see
/// [`WalkScope::learn_root_listing`]). Only the root's batch carries any.
fn learn_root_spellings(scope: &mut WalkScope, spellings: &[String]) {
    for spelling in spellings {
        scope.learn_root_spelling(spelling);
    }
}

/// The names one listing gives to more than one object, each with whether they
/// are all folders (`None` when a file and a folder share the name).
///
/// Google Drive and MEGA keep several files or folders of one name in one
/// folder. Their path is the same, so a request by path reaches one of them,
/// not necessarily the one compared, and a sync could download, replace or
/// delete another. No walk makes a row of such a name: it is recorded as
/// unseen (`duplicate_name`), which leaves it alone on both sides. The scan
/// stays complete: the name is known, and so is what is around it.
///
/// Only the ids the server gives tell two objects from one listed twice, as an
/// S3 folder marker next to its common prefix is: rows without an id, or with
/// an empty one, are never named here.
pub(crate) fn doubled_names(
    entries: &[crate::providers::RemoteEntry],
) -> HashMap<String, Option<bool>> {
    let mut first: HashMap<&str, (&str, bool)> = HashMap::new();
    let mut doubled: HashMap<String, Option<bool>> = HashMap::new();
    for entry in entries {
        let Some(id) = ["id", "handle"]
            .iter()
            .filter_map(|key| entry.metadata.get(*key))
            .map(String::as_str)
            .find(|id| !id.is_empty())
        else {
            continue;
        };
        let (first_id, first_is_dir) = *first
            .entry(entry.name.as_str())
            .or_insert((id, entry.is_dir));
        if first_id == id {
            continue;
        }
        let kind = doubled
            .entry(entry.name.clone())
            .or_insert(Some(first_is_dir));
        if *kind != Some(entry.is_dir) {
            *kind = None;
        }
    }
    doubled
}

/// Whether the walk lists `dir`, a folder the listing of `listed_dir` named
/// (see [`WalkScope`]). A folder it does not list is a part of the tree it did
/// not see: the listing named it, so a sync must not read what it holds as
/// absent. It is counted as a listing failure, which makes the scan incomplete
/// for every caller that gates a delete on that, and named as an unseen path
/// with the reason, so a run is bounded around it. That holds for a folder
/// already listed when it is reached at another relative path: the walk
/// builds relative paths from names, so what stands under that second place
/// is never read. A listing that names the same folder twice under the same
/// name (an S3 folder marker next to its common prefix) puts both at the same
/// relative path, which the walk did read: the repeat is dropped and nothing
/// is unseen. `placed` holds, for each folder followed, the relative path it
/// was followed at.
fn admit_scan_dir(
    scope: &mut WalkScope,
    placed: &mut HashMap<String, String>,
    listed_dir: &str,
    dir: &RemoteScanDir,
    boundaries: &mut ScanBoundaries,
    completeness: &mut ScanCompleteness,
    room: usize,
) -> bool {
    let step = scope.admit(listed_dir, &dir.abs_dir);
    if step == WalkStep::Follow {
        placed.insert(walk_path_key(&dir.abs_dir), dir.rel_prefix.clone());
        return true;
    }
    if step == WalkStep::AlreadyListed
        && placed
            .get(&walk_path_key(&dir.abs_dir))
            .is_some_and(|rel_prefix| *rel_prefix == dir.rel_prefix)
    {
        return false;
    }
    tracing::warn!(
        "[scan_remote_tree] not listing {} (path {:?} in the listing of {}): {}",
        dir.rel_prefix,
        dir.abs_dir,
        listed_dir,
        step.reason()
    );
    completeness.list_errors += 1;
    record_unseen(
        boundaries,
        completeness,
        &dir.rel_prefix,
        step.reason(),
        // The listing typed it a folder: only folders are walked.
        Some(true),
        room,
    );
    false
}

#[derive(Debug, Clone)]
struct RemoteScanDir {
    abs_dir: String,
    rel_prefix: String,
    depth: usize,
}

struct RemoteScanBatch {
    /// The directory listed, as the walk asked the provider for it.
    listed_dir: String,
    /// For the scan root only: the parents its entries name (see
    /// [`listed_parent`]), from which the walk learns how the provider spells
    /// the root. Empty for every other directory.
    root_spellings: Vec<String>,
    files: Vec<RemoteEntry>,
    dirs: Vec<RemoteScanDir>,
    skipped_links: Vec<SkippedLink>,
    /// The listing stopped part way because the scan was cancelled.
    cancelled: bool,
    /// The directory held more skipped links than the budget the walk gave
    /// the listing, and the ones beyond it were not kept.
    links_over_budget: bool,
    policy_denied: Vec<UnseenPath>,
    policy_denied_over_budget: bool,
    /// The names this directory holds more than once (see [`doubled_names`]).
    doubled: Vec<UnseenPath>,
    /// See [`ScanBoundaries::saved_versions`].
    saved_versions: Vec<String>,
    /// The listing left out rows the provider could not read.
    gaps: bool,
}

/// A directory a scan could not list, and why.
struct RemoteScanFailure {
    rel_prefix: String,
    message: String,
    /// It is the scan root and it does not exist (see [`root_is_absent`]).
    root_absent: bool,
    /// [`is_transport_level`] of the typed listing error. A scan time limit,
    /// a lease failure, and a checker failure are not a dead session.
    transport: bool,
}

/// The stderr line for a directory that did not list. A scan root that does
/// not exist is not reported here: whether it is a destination the run is
/// about to create or a missing source it refuses is the caller's to say,
/// with its path. "Failed to list" read as an error on a first sync into a
/// new folder, which is a clean run.
fn listing_failure_line(failure: &RemoteScanFailure) -> Option<String> {
    (!failure.root_absent).then(|| format!("[scan_remote_tree] warning: {}", failure.message))
}

/// Remember a directory that did not list.
///
/// The user still sees the first message. A later dead transport is recorded
/// on its own, so a pooled caller can drop the session without hiding the
/// earlier business error.
fn note_listing_failure(boundaries: &mut ScanBoundaries, failure: &RemoteScanFailure) {
    if failure.transport {
        boundaries.transport_failure = true;
    }
    boundaries
        .first_failure
        .get_or_insert_with(|| failure.message.clone());
}

#[allow(clippy::too_many_arguments)]
fn spawn_remote_scan_task(
    join_set: &mut JoinSet<Result<RemoteScanBatch, RemoteScanFailure>>,
    provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>>,
    resource_manager: Arc<TransferResourceManager>,
    session_pool: Arc<TransferSessionPoolHandle>,
    warm_workers: WarmScanWorkers,
    dir: RemoteScanDir,
    opts: ScanOptions,
    excludes: Arc<crate::sync_exclude::ExcludeMatcher>,
    want_remote_checksum: bool,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    link_budget: usize,
) {
    join_set.spawn(async move {
        let failure = |message: String| RemoteScanFailure {
            rel_prefix: dir.rel_prefix.clone(),
            message,
            root_absent: false,
            transport: false,
        };
        let _checker_lease = resource_manager
            .acquire(ResourceRequest::checker())
            .await
            .map_err(|error| failure(format!("failed to acquire checker slot: {}", error)))?;
        let session_lease = session_pool
            .acquire()
            .await
            .map_err(|error| failure(format!("failed to acquire list lease: {}", error)))?;
        if scan_cancelled(&cancel) {
            drop(session_lease);
            return Ok(RemoteScanBatch {
                listed_dir: dir.abs_dir.clone(),
                root_spellings: Vec::new(),
                files: Vec::new(),
                dirs: Vec::new(),
                skipped_links: Vec::new(),
                cancelled: true,
                links_over_budget: false,
                policy_denied: Vec::new(),
                policy_denied_over_budget: false,
                doubled: Vec::new(),
                saved_versions: Vec::new(),
                gaps: false,
            });
        }
        let mut worker = match warm_workers.take().await {
            Some(worker) => worker,
            None => {
                let provider_lock = provider.lock().await;
                provider_lock
                    .as_ref()
                    .ok_or_else(|| failure("provider disconnected".to_string()))?
                    .clone_for_list()
                    .map_err(|error| RemoteScanFailure {
                        rel_prefix: dir.rel_prefix.clone(),
                        message: error.to_string(),
                        root_absent: false,
                        transport: is_transport_level(&error),
                    })?
            }
        };
        let result = scan_remote_dir(
            &mut worker,
            &dir,
            &opts,
            &excludes,
            want_remote_checksum,
            &cancel,
            link_budget,
        )
        .await;
        // Parked before the lease is released, so the waiter that wakes on
        // the freed permit finds the warm worker ready to pop.
        warm_workers.park(worker, result.is_ok()).await;
        drop(session_lease);
        result
    });
}

/// Warm scan workers shared by the tasks of one remote walk (the scan twin of
/// the transfer executor's warm worker pool). A worker is parked only when it
/// opted into reuse and its directory listed cleanly; a failed listing may
/// leave the session in an unknown state, so that worker is dropped instead.
/// The pool is bounded by the list-session leases: never more than
/// `max_leases` workers exist at once.
#[derive(Clone, Default)]
struct WarmScanWorkers {
    workers: Arc<Mutex<Vec<Box<dyn StorageProvider>>>>,
}

impl WarmScanWorkers {
    async fn take(&self) -> Option<Box<dyn StorageProvider>> {
        self.workers.lock().await.pop()
    }

    async fn park(&self, worker: Box<dyn StorageProvider>, listed_ok: bool) {
        if scan_worker_is_reusable(listed_ok, worker.supports_transfer_worker_reuse()) {
            self.workers.lock().await.push(worker);
        }
    }
}

/// The reuse gate of [`WarmScanWorkers`]: only a clean listing on a worker
/// that opted in is recycled.
fn scan_worker_is_reusable(listed_ok: bool, opted_in: bool) -> bool {
    listed_ok && opted_in
}

/// Whether a walk tries the provider's flat recursive listing before the BFS.
/// A depth limit is no reason to skip it: the listing stops where the walk would
/// and names the directories it stops at, so both answer the same tree. A limit
/// of zero is the exception, and it is decided before the provider is asked: the
/// walk lists nothing at all there, so the listing has no directory it may name
/// in its place, and the whole tree is left unseen.
fn uses_recursive_fastpath(
    opts: &ScanOptions,
    cancel: &Option<Arc<std::sync::atomic::AtomicBool>>,
) -> bool {
    opts.local_access.is_none()
        && !opts.compute_remote_checksum
        && !opts.remote_totals_only
        && !opts.disable_recursive_fastpath
        && opts.max_depth != Some(0)
        && !scan_cancelled(cancel)
}

/// Returns true when an optional cancel flag has been raised by the UI.
fn scan_cancelled(cancel: &Option<Arc<std::sync::atomic::AtomicBool>>) -> bool {
    cancel
        .as_ref()
        .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false)
}

/// List one directory of a remote walk. `excludes` is the walk's list,
/// compiled once for the whole walk rather than once per directory.
#[allow(clippy::too_many_arguments)]
async fn scan_remote_dir(
    provider: &mut Box<dyn StorageProvider>,
    dir: &RemoteScanDir,
    opts: &ScanOptions,
    excludes: &crate::sync_exclude::ExcludeMatcher,
    want_remote_checksum: bool,
    cancel: &Option<Arc<std::sync::atomic::AtomicBool>>,
    link_budget: usize,
) -> Result<RemoteScanBatch, RemoteScanFailure> {
    let listed = match opts.dir_list_timeout {
        Some(limit) => {
            match tokio::time::timeout(limit, list_with_transport_retry(provider, &dir.abs_dir))
                .await
            {
                Ok(listed) => listed,
                // A directory that never answered is unreadable, not absent:
                // asking the same server whether the root exists could stall
                // as long again, so the timeout skips that question.
                Err(_) => {
                    return Err(RemoteScanFailure {
                        rel_prefix: dir.rel_prefix.clone(),
                        root_absent: false,
                        transport: false,
                        message: format!("timed out listing {} after {limit:?}", dir.abs_dir),
                    })
                }
            }
        }
        None => list_with_transport_retry(provider, &dir.abs_dir).await,
    };
    let (entries, gaps) = match listed {
        Ok(listed) => listed,
        Err(error) => {
            let transport = is_transport_level(&error);
            return Err(RemoteScanFailure {
                rel_prefix: dir.rel_prefix.clone(),
                root_absent: root_is_absent(provider, dir).await,
                transport,
                message: format!("failed to list {}: {}", dir.abs_dir, error),
            });
        }
    };
    let mut files = Vec::new();
    let mut file_rels = HashSet::new();
    let mut dirs = Vec::new();
    let mut skipped_links = Vec::new();
    let mut policy_denied: Vec<UnseenPath> = Vec::new();
    let mut denied_keys = HashSet::new();
    let mut policy_denied_over_budget = false;
    let mut cancelled = false;
    let mut links_over_budget = false;
    let mut root_spellings: Vec<String> = Vec::new();
    if dir.depth == 0 {
        // Every entry counts, filtered or not: this is evidence of how the
        // provider spells the root, not a row.
        for entry in &entries {
            if root_spellings.len() >= MAX_ROOT_SPELLINGS {
                break;
            }
            if let Some(parent) = listed_parent(&entry.name, &entry.path) {
                if !root_spellings.contains(&parent) {
                    root_spellings.push(parent);
                }
            }
        }
    }

    let mut listing_scope = WalkScope::new(&dir.abs_dir);
    listing_scope.learn_root_listing(&entries);
    // A walk that only counts what the server stores has no path to protect.
    let mut doubled_here = if opts.remote_totals_only {
        HashMap::new()
    } else {
        doubled_names(&entries)
    };
    let mut doubled: Vec<UnseenPath> = Vec::new();
    let mut doubled_done = HashSet::new();
    let mut saved_versions = Vec::new();
    for entry in entries {
        if scan_cancelled(cancel) {
            cancelled = true;
            break;
        }
        if dir.depth == 0 && listing_scope.is_root_entry(&entry) {
            continue;
        }
        if opts.skip_symlinks && entry.is_symlink {
            continue;
        }
        let entry_rel = if dir.rel_prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{}/{}", dir.rel_prefix, entry.name)
        };
        // SEC: the entry name is provider-controlled. A malicious or MITM'd
        // listing entry named `..` (or `../../etc/...`) would otherwise let a
        // Download/Both sync write outside the local target root. Reject any
        // traversing name before it becomes a rel_path (skipping a bad dir also
        // keeps it out of the rel_prefix of its children). This is the one
        // walker every scan path uses, so the guard lives here once.
        if let Err(reason) = crate::sync::validate_relative_path(&entry_rel) {
            if opts.local_access.is_some() {
                if policy_denied.len() + skipped_links.len() < link_budget {
                    policy_denied.push(UnseenPath {
                        rel_path: String::new(),
                        reason: "policy_denied",
                        is_dir: None,
                    });
                } else {
                    policy_denied_over_budget = true;
                }
            }
            tracing::warn!(
                "[scan_remote_tree] skipping remote entry {:?} under {}: {}",
                entry.name,
                dir.abs_dir,
                reason
            );
            continue;
        }
        // An excluded directory is not walked: its whole subtree is excluded.
        // The provider's own name is matched too: it may hold a `/`.
        if excludes.is_excluded_entry(&entry_rel, &entry.name) {
            if entry.is_walkable_dir()
                && excludes.saved_versions_folder(&entry_rel, true).is_some()
                && opts.may_name(&entry_rel)
            {
                saved_versions.push(entry_rel);
            }
            continue;
        }
        if let Some(scope) = opts.local_access.as_deref() {
            if let Err(refused) = scope.validate_relative(&entry_rel) {
                if !denied_keys.contains(&refused.rel_path) {
                    if policy_denied.len() + skipped_links.len() < link_budget {
                        denied_keys.insert(refused.rel_path.clone());
                        policy_denied.push(UnseenPath {
                            rel_path: refused.rel_path,
                            reason: "policy_denied",
                            is_dir: None,
                        });
                    } else {
                        policy_denied_over_budget = true;
                    }
                }
                continue;
            }
        }
        // A file the caller did not ask for is dropped below, not reported.
        let asked_for = entry.is_dir
            || (!opts.skip_filenames.iter().any(|name| name == &entry.name)
                && opts
                    .files_from
                    .as_ref()
                    .is_none_or(|set| set.contains(entry_rel.as_str())));
        if asked_for {
            if let Some(is_dir) = doubled_here.remove(&entry.name) {
                doubled_done.insert(entry_rel.clone());
                doubled.push(UnseenPath {
                    rel_path: entry_rel,
                    reason: "duplicate_name",
                    is_dir,
                });
                continue;
            }
            if doubled_done.contains(&entry_rel) {
                continue;
            }
        }
        if entry.is_dir {
            // A symlink to a directory is never walked (GAP-A02): syncing
            // through one would duplicate the target's tree, and a link to
            // `..` never terminates. The CLI walker already refused it; the
            // shared walker, which the GUI and now the CLI use, did not.
            if entry.is_walkable_dir() {
                dirs.push(RemoteScanDir {
                    abs_dir: entry.path.clone(),
                    rel_prefix: entry_rel,
                    depth: dir.depth + 1,
                });
            } else if skipped_links.len() + policy_denied.len() < link_budget {
                // Reported, so a sync leaves the link's path alone on both
                // sides instead of reading the absence behind it as a delete.
                tracing::warn!(
                    "[scan_remote_tree] skipping symlink {} -> {}: not followed",
                    entry_rel,
                    entry.link_target.as_deref().unwrap_or("?")
                );
                skipped_links.push(SkippedLink {
                    rel_path: entry_rel,
                    link_target: entry.link_target.clone(),
                    // This arm sits inside `entry.is_dir`: the link stands
                    // where a directory does, and the provider typed it.
                    is_dir: Some(true),
                });
            } else {
                // Past the budget the walk's cap leaves: counted, not kept.
                links_over_budget = true;
            }
            continue;
        }
        if opts.skip_filenames.iter().any(|name| name == &entry.name) {
            continue;
        }
        if let Some(ref set) = opts.files_from {
            if !set.contains(entry_rel.as_str()) {
                continue;
            }
        }
        // A listing that names a file twice gives one row: the rows are keyed
        // by relative path, and a second one is the same file counted again.
        if !file_rels.insert(entry_rel.clone()) {
            continue;
        }
        let (checksum_alg, checksum_hex) = if want_remote_checksum {
            // SHA-256 is the only digest the comparison uses; naming it lets
            // a backend that computes on request (FTP) skip the others.
            match provider.checksum_for(&entry.path, "sha256").await {
                Ok(map) => pick_preferred_checksum(&map),
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        };
        files.push(RemoteEntry {
            rel_path: entry_rel,
            size: entry.size,
            mtime: entry.modified,
            checksum_alg,
            checksum_hex,
        });
    }

    Ok(RemoteScanBatch {
        listed_dir: dir.abs_dir.clone(),
        root_spellings,
        files,
        dirs,
        skipped_links,
        cancelled,
        links_over_budget,
        policy_denied,
        policy_denied_over_budget,
        doubled,
        saved_versions,
        gaps,
    })
}

/// Whether a directory that did not list is a scan root that does not exist.
/// Such a root is no gap: a sync into a directory it has yet to create scans it
/// as an empty tree, and a sync that reads from it is refused as a missing
/// source (see [`ScanBoundaries::root_missing`]). The listing error does not say so
/// (a provider may report a directory it cannot read as `NotFound`, and FTP
/// answers 550 for a missing and a forbidden directory alike), so the
/// provider is asked whether the root exists: any answer but "no" leaves the
/// root a gap.
async fn root_is_absent(provider: &mut Box<dyn StorageProvider>, dir: &RemoteScanDir) -> bool {
    dir.rel_prefix.is_empty() && matches!(provider.exists(&dir.abs_dir).await, Ok(false))
}

/// Run `provider.list(dir)` with one automatic reconnect on transport-level
/// failures.
///
/// Motivation: FTP control channels can land in a half-open state after a
/// previous upload that failed mid-way (e.g. `553 No such file`). The
/// subsequent `list` call then returns *"Data connection is already open"*
/// or similar: symptoms of a dead session, not a missing directory. Left
/// alone, `scan_remote_tree` was silently treating the failure as an empty
/// listing, which let sync duplicate files that actually existed. We now
/// detect transport-level errors, `disconnect()` + `connect()` the provider,
/// and retry `list()` exactly once. Business-level errors (`NotFound`,
/// `PermissionDenied`, `NotSupported`) bypass the reconnect.
async fn list_with_transport_retry(
    provider: &mut Box<dyn StorageProvider>,
    abs_dir: &str,
) -> Result<(Vec<crate::providers::RemoteEntry>, bool), ProviderError> {
    match provider.list_with_gaps(abs_dir).await {
        Ok(v) => Ok(v),
        Err(e) if is_transport_level(&e) => {
            eprintln!(
                "[scan_remote_tree] transport error on {}: {}: reconnecting",
                abs_dir, e
            );
            // Best-effort tear-down; we already know the session is dirty.
            let _ = provider.disconnect().await;
            provider.connect().await?;
            provider.list_with_gaps(abs_dir).await
        }
        Err(e) => Err(e),
    }
}

/// Whether this failure leaves the TCP/TLS/SSH session unusable.
///
/// [`list_with_transport_retry`] reconnects and lists once on a match. The
/// CLI and MCP pools call the same function and drop the pooled entry
/// instead of running the failed call again. The string arm is
/// [`transport_failure_text`]. The walk stores this function's result on
/// [`ScanBoundaries::transport_failure`], including a failure that was not
/// the first. It does not parse the rendered sentence. `aeroftp_check_tree`
/// drops the pooled session from the flag.
pub(crate) fn is_transport_level(e: &ProviderError) -> bool {
    match e {
        ProviderError::NotConnected
        | ProviderError::ConnectionFailed(_)
        | ProviderError::ConnectionLost(_)
        | ProviderError::Timeout
        | ProviderError::NetworkError(_)
        | ProviderError::IoError(_) => true,
        ProviderError::TransferFailed(msg)
        | ProviderError::ServerError(msg)
        | ProviderError::Other(msg)
        | ProviderError::Unknown(msg) => transport_failure_text(msg),
        _ => false,
    }
}

/// The error Display inside a scan `first_failure`.
///
/// The scan writes `failed to list {path}: {Display}`. The path is the text
/// before the first `: `, so a directory named `Timeout` is not read as
/// [`ProviderError::Timeout`]. A message that is not a scan line is already
/// the Display (or a provider string) and is returned unchanged.
fn rendered_provider_display(message: &str) -> &str {
    match message.strip_prefix("failed to list ") {
        Some(rest) => rest
            .split_once(": ")
            .map(|(_, display)| display)
            .unwrap_or(message),
        None => message,
    }
}

/// True when `message` is the kind of text [`is_transport_level`] matches
/// once a [`ProviderError`] has been rendered.
///
/// The scan stores that rendering in `first_failure` as
/// `failed to list {path}: {Display}`. The string needles are the same ones
/// the typed classifier uses, so the two cannot drift. The typed transport
/// variants are recognized from their Display: `Connection failed:`,
/// `Connection lost:`, `Network error:`, `IO error:`, `Not connected to
/// server`, and the exact word `Timeout`.
///
/// `Timeout` is the whole Display, not a substring. A path that contains
/// that word leaves the session. A scan that hit its own time limit says
/// `timed out listing ...`, which is not that Display and does not match,
/// even when the directory name contains a transport phrase.
pub(crate) fn transport_failure_text(message: &str) -> bool {
    // The scan's own time limit is not a dead transport, whatever the path says.
    if message.starts_with("timed out listing ") {
        return false;
    }
    let text = rendered_provider_display(message);
    // ProviderError::Timeout renders as this word and nothing else.
    if text == "Timeout" {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    const DISPLAY_PREFIXES: &[&str] = &[
        "connection failed:",
        "connection lost:",
        "network error:",
        "io error:",
    ];
    const PATTERNS: &[&str] = &[
        "data connection is already open",
        "data connection already open",
        "connection is already open",
        "broken pipe",
        "pipe closed",
        "connection reset",
        "connection closed",
        "connection aborted",
        "connection refused",
        "not connected",
        "eof from server",
        "unexpected eof",
        "channel closed",
        "session closed",
        "socket closed",
        "stream closed",
        "bad file descriptor",
    ];
    // A translated OS message carries none of these phrases; its
    // code does (#1506 row 164).
    let by_code = crate::providers::types::os_error_kind(text).is_some_and(|kind| {
        crate::providers::types::os_error_kind_closes_the_session(kind)
            || kind == std::io::ErrorKind::ConnectionRefused
    });
    by_code
        || lower.contains("connection lost:")
        || DISPLAY_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        || PATTERNS.iter().any(|pattern| lower.contains(pattern))
}

/// Pick a preferred hash from a provider checksum map. Returns `(algo, hex)`.
///
/// Order: SHA-256 → SHA-1 → MD5 → first available entry. Keys are matched
/// case-insensitively against known aliases since providers spell them
/// inconsistently (`"sha-256"`, `"SHA256"`, `"sha256Hex"`, etc.).
fn pick_preferred_checksum(
    checksums: &std::collections::HashMap<String, String>,
) -> (Option<String>, Option<String>) {
    if checksums.is_empty() {
        return (None, None);
    }
    let preferred = [
        ("sha-256", "sha256"),
        ("sha256", "sha256"),
        ("sha_256", "sha256"),
        ("sha-1", "sha1"),
        ("sha1", "sha1"),
        ("md5", "md5"),
    ];
    let lower_map: std::collections::HashMap<String, &String> = checksums
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();
    for (key, canonical) in preferred {
        if let Some(val) = lower_map.get(key) {
            return (Some(canonical.to_string()), Some((*val).clone()));
        }
    }
    // Fallback: any key. Stable ordering is not required: the consumer
    // compares by both algo label and value.
    checksums
        .iter()
        .next()
        .map(|(k, v)| (Some(k.clone()), Some(v.clone())))
        .unwrap_or((None, None))
}

#[cfg(test)]
thread_local! {
    static REQUESTED103_HASHES: std::cell::RefCell<Option<Vec<std::path::PathBuf>>> = const { std::cell::RefCell::new(None) };
}

fn compute_sha256(path: &Path) -> std::io::Result<String> {
    #[cfg(test)]
    REQUESTED103_HASHES.with(|paths| {
        if let Some(paths) = paths.borrow_mut().as_mut() {
            paths.push(path.to_path_buf());
        }
    });
    use std::fs::File;
    use std::io::Read;

    let mut file = File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    pub(crate) fn requested103_scope(root: &Path) -> Arc<super::super::access::LocalAccessScope> {
        Arc::new(
            super::super::access::LocalAccessScope::new(
                root,
                Arc::new(crate::mcp::security::McpLocalPathPolicy::for_home(root).unwrap()),
            )
            .unwrap(),
        )
    }

    pub(crate) fn requested103_tree(pool: bool) -> WalkTreeProvider {
        use crate::providers::RemoteEntry as E;
        WalkTreeProvider::new(
            HashMap::from([
                (
                    "/root".into(),
                    vec![
                        E::directory(".ssh".into(), "/root/.ssh".into()),
                        E::file("allowed.txt".into(), "/root/allowed.txt".into(), 4),
                        E::file("orphan.txt".into(), "/root/orphan.txt".into(), 4),
                    ],
                ),
                (
                    "/root/.ssh".into(),
                    vec![E::file("key".into(), "/root/.ssh/key".into(), 4)],
                ),
            ]),
            pool,
        )
    }

    #[test]
    fn requested103_local_denial_precedes_descend_and_hash() {
        let home = tempdir().unwrap();
        for rel in [
            ".ssh/key",
            ".config/aeroftp/db",
            ".config/gcloud/token",
            ".vault-token",
            ".ssh-backup/key",
            "allowed.txt",
        ] {
            fs::create_dir_all(home.path().join(rel).parent().unwrap()).unwrap();
            fs::write(home.path().join(rel), b"fixture").unwrap();
        }
        let opts = ScanOptions {
            local_access: Some(requested103_scope(home.path())),
            compute_checksum: true,
            ..Default::default()
        };
        REQUESTED103_HASHES.with(|paths| *paths.borrow_mut() = Some(Vec::new()));
        let (entries, health, boundaries) =
            scan_local_tree_checked(home.path().to_str().unwrap(), &opts);
        let hashed = REQUESTED103_HASHES.with(|paths| paths.borrow_mut().take().unwrap());
        assert!(health.is_complete());
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.sha256.is_some()));
        assert_eq!(hashed.len(), 2);
        assert!(hashed
            .iter()
            .all(|p| p == &home.path().join("allowed.txt")
                || p == &home.path().join(".ssh-backup/key")));
        assert_eq!(boundaries.unseen.len(), 4);
        assert!(boundaries
            .unseen
            .iter()
            .all(|p| p.reason == "policy_denied"));
    }

    #[tokio::test]
    async fn requested103_remote_projection_protects_missing_local_and_both_aggregators() {
        for pool in [false, true] {
            let home = tempdir().unwrap();
            let mut provider = requested103_tree(pool);
            provider.record_checksums = true;
            let events = provider.events.clone();
            let opts = ScanOptions {
                local_access: Some(requested103_scope(home.path())),
                compute_remote_checksum: true,
                ..Default::default()
            };
            let (files, health, boundaries) = walk_tree_with(provider, opts, None).await;
            assert!(health.is_complete(), "{health:?}");
            assert_eq!(files.len(), 2);
            assert_eq!(boundaries.unseen.len(), 1);
            assert_eq!(boundaries.unseen[0].rel_path, ".ssh");
            assert_eq!(boundaries.unseen[0].reason, "policy_denied");
            let events = events.lock().unwrap();
            assert!(
                events.iter().all(|(_, path)| !path.contains(".ssh")),
                "{events:?}"
            );
            assert_eq!(events.iter().filter(|(op, _)| op == "checksum").count(), 2);
            assert!(!home.path().join(".ssh").exists());
        }
    }

    /// The scan cannot use WebDAV's `Depth: infinity` answer, so it does not
    /// ask for it: the wait for a server that never answers it came back on
    /// every Compare. The tree is still walked whole.
    #[tokio::test]
    async fn a_webdav_scan_walks_without_asking_for_the_whole_tree() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let app = axum::Router::new().fallback(axum::routing::any(
            move |request: axum::extract::Request| {
                let counter = Arc::clone(&counter);
                async move {
                    let depth = request.headers().get("depth").cloned();
                    if depth.is_some_and(|depth| depth == "infinity") {
                        counter.fetch_add(1, Ordering::SeqCst);
                        return (axum::http::StatusCode::FORBIDDEN, String::new());
                    }
                    let folder = |href: &str| {
                        format!(
                            "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
                        )
                    };
                    let file = |href: &str| {
                        format!(
                            "<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>4</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
                        )
                    };
                    let rows = match request.uri().path().trim_end_matches('/') {
                        "" => folder("/") + &folder("/sub/") + &file("/a.txt"),
                        "/sub" => folder("/sub/") + &file("/sub/b.txt"),
                        _ => return (axum::http::StatusCode::NOT_FOUND, String::new()),
                    };
                    (
                        axum::http::StatusCode::MULTI_STATUS,
                        format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">{rows}</d:multistatus>"),
                    )
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut provider =
            crate::providers::webdav::WebDavProvider::new(crate::providers::WebDavConfig {
                url,
                username: "user".to_string(),
                password: secrecy::SecretString::from("pass".to_string()),
                initial_path: None,
                provider_id: None,
                verify_cert: true,
                anonymous: false,
            })
            .unwrap();
        provider.connect().await.unwrap();
        let holder: Arc<Mutex<Option<Box<dyn StorageProvider>>>> =
            Arc::new(Mutex::new(Some(Box::new(provider))));
        let model =
            crate::provider_transfer_executor::resolve_provider_list_session_model(&holder, 1)
                .await;
        let (files, completeness, _) = scan_remote_tree_with_provider_lock_checked(
            holder,
            "/",
            &ScanOptions::default(),
            &model,
            None,
            None,
        )
        .await;
        server.abort();
        assert!(completeness.is_complete(), "{completeness:?}");
        let mut names: Vec<_> = files.into_iter().map(|file| file.rel_path).collect();
        names.sort();
        assert_eq!(names, ["a.txt", "sub/b.txt"]);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn requested103_budget_overflow_and_invalid_remote_keys_refuse_whole_run() {
        for pool in [false, true] {
            let home = tempdir().unwrap();
            let opts = ScanOptions {
                local_access: Some(requested103_scope(home.path())),
                max_entries: Some(1),
                ..Default::default()
            };
            let mut tree = requested103_tree(pool);
            tree.dirs
                .get_mut("/root")
                .unwrap()
                .push(crate::providers::RemoteEntry::directory(
                    ".aws".into(),
                    "/root/.aws".into(),
                ));
            let events = tree.events.clone();
            let (_, health, bounded) = walk_tree_with(tree, opts.clone(), None).await;
            assert!(health.truncated);
            assert_eq!(bounded.unbounded, Some("policy_denied"));
            assert!(events
                .lock()
                .unwrap()
                .iter()
                .all(|(_, path)| !path.contains(".ssh") && !path.contains(".aws")));
            // With no budget the scheduler never lists a directory, so it has
            // observed no policy denial and must keep ordinary truncation.
            let zero = ScanOptions {
                max_entries: Some(0),
                ..opts
            };
            let (_, _, bounded) = walk_tree_with(requested103_tree(pool), zero, None).await;
            assert_eq!(bounded.unbounded, Some("entry_cap"));
            let mut tree = requested103_tree(pool);
            tree.dirs
                .get_mut("/root")
                .unwrap()
                .push(crate::providers::RemoteEntry::file(
                    "../escape".into(),
                    "/root/../escape".into(),
                    4,
                ));
            let opts = ScanOptions {
                local_access: Some(requested103_scope(home.path())),
                ..Default::default()
            };
            let (_, _, bounded) = walk_tree_with(tree, opts, None).await;
            assert_eq!(bounded.unbounded, Some("policy_denied"));
        }
    }

    #[test]
    fn requested103_local_policy_budget_overflow_is_unbounded() {
        let home = tempdir().unwrap();
        for rel in [".ssh", ".aws"] {
            fs::create_dir(home.path().join(rel)).unwrap();
        }
        let opts = ScanOptions {
            local_access: Some(requested103_scope(home.path())),
            max_entries: Some(1),
            ..Default::default()
        };
        let (files, health, boundaries) =
            scan_local_tree_checked(home.path().to_str().unwrap(), &opts);
        assert!(files.is_empty());
        assert!(health.truncated);
        assert_eq!(boundaries.unseen.len(), 1);
        assert_eq!(boundaries.unbounded, Some("policy_denied"));
    }

    /// Policy must replace an earlier generic gap and survive later generic
    /// errors, for both a root denial and a named denial without budget room.
    #[test]
    fn requested103_policy_boundary_reason_survives_generic_failures() {
        for earlier in [
            "entry_cap",
            "cancelled",
            "list_error",
            "depth_limit",
            "scan_session_lost",
        ] {
            for rel in ["", ".ssh"] {
                let mut boundaries = ScanBoundaries {
                    unbounded: Some(earlier),
                    ..Default::default()
                };
                let mut health = ScanCompleteness::default();
                record_unseen(&mut boundaries, &mut health, rel, "policy_denied", None, 0);
                assert_eq!(
                    boundaries.unbounded,
                    Some("policy_denied"),
                    "{earlier}: {rel}"
                );
                assert!(boundaries.unseen.is_empty());
                record_cancelled(&mut health, &mut boundaries);
                absorb_skipped_links(&mut boundaries, &mut health, Vec::new(), true, 0);
                record_unseen(
                    &mut boundaries,
                    &mut health,
                    "ordinary",
                    "unreadable",
                    None,
                    0,
                );
                assert_eq!(boundaries.unbounded, Some("policy_denied"));
            }
        }
        let mut boundaries = ScanBoundaries::default();
        record_unseen(
            &mut boundaries,
            &mut Default::default(),
            "ordinary",
            "unreadable",
            None,
            0,
        );
        assert_eq!(boundaries.unbounded, Some("entry_cap"));
    }

    #[cfg(unix)]
    #[test]
    fn requested103_unrepresentable_local_path_is_unbounded() {
        use std::os::unix::ffi::OsStrExt;
        let home = tempdir().unwrap();
        fs::write(
            home.path()
                .join(std::ffi::OsStr::from_bytes(b"invalid\xff")),
            b"data",
        )
        .unwrap();
        let opts = ScanOptions {
            local_access: Some(requested103_scope(home.path())),
            compute_checksum: true,
            ..Default::default()
        };
        let (files, _, boundaries) = scan_local_tree_checked(home.path().to_str().unwrap(), &opts);
        assert!(files.is_empty());
        assert_eq!(boundaries.unbounded, Some("policy_denied"));
    }

    #[test]
    fn requested103_preflight_symmetry_cap_and_fastpath() {
        let home = tempdir().unwrap();
        let opts = ScanOptions {
            local_access: Some(requested103_scope(home.path())),
            ..Default::default()
        };
        assert!(!uses_recursive_fastpath(&opts, &None));
        assert!(uses_recursive_fastpath(&ScanOptions::default(), &None));
        let local = |rel: &str| LocalEntry {
            rel_path: rel.into(),
            size: 4,
            mtime: None,
            sha256: None,
        };
        let remote = |rel: &str| RemoteEntry {
            rel_path: rel.into(),
            size: 4,
            mtime: None,
            checksum_alg: None,
            checksum_hex: None,
        };
        let mut locals = vec![local(".ssh/key"), local("allowed.txt")];
        let mut remotes = vec![
            remote(".ssh/new/key"),
            remote(".vault-token"),
            remote(".ssh-backup/key"),
        ];
        let mut boundaries = ScanBoundaries::default();
        super::super::access::preflight(&opts, &locals, &remotes, &mut boundaries);
        let bound = ScanBound::apply(
            home.path().to_str().unwrap(),
            &mut locals,
            &mut remotes,
            &boundaries,
            ScanBoundaries::default(),
        );
        assert!(bound.refusal().is_none());
        assert_eq!(
            locals
                .iter()
                .map(|e| e.rel_path.as_str())
                .collect::<Vec<_>>(),
            ["allowed.txt"]
        );
        assert_eq!(
            remotes
                .iter()
                .map(|e| e.rel_path.as_str())
                .collect::<Vec<_>>(),
            [".ssh-backup/key"]
        );
        let capped = ScanOptions {
            max_entries: Some(0),
            ..opts.clone()
        };
        let mut boundaries = ScanBoundaries::default();
        super::super::access::preflight(&capped, &[local(".ssh/key")], &[], &mut boundaries);
        assert_eq!(boundaries.unbounded, Some("policy_denied"));
        assert!(!uses_recursive_fastpath(&opts, &None));
    }

    /// The compare command answers the unbounded verdict on its own, before it
    /// decrypts the remote paths, so it never reaches `for_sync` for that case.
    /// Both say it with `unbounded_refusal`, and this pins them to one
    /// sentence: a second copy of the format string would drift from the one
    /// the compare shows, and the two surfaces would disagree on what stopped
    /// the run.
    #[test]
    fn the_unbounded_refusal_is_phrased_in_one_place() {
        let expected = unbounded_refusal("remote", "the scan was cancelled");

        let bound = ScanBound::for_sync(
            "/nonexistent-local-root",
            Vec::<&str>::new(),
            Vec::<&str>::new(),
            &ScanBoundaries::default(),
            ScanBoundaries {
                unbounded: Some("the scan was cancelled"),
                ..Default::default()
            },
        );

        assert_eq!(bound.refusal(), Some(expected.as_str()));
    }

    /// CLAUDE-AV-B3-13: the provider-backed remote walk must report that it did
    /// not see the whole tree. Every abort below used to leave a stderr warning
    /// and return a plain `Vec`, which downstream cannot tell apart from a
    /// remote where those files genuinely no longer exist: running a preset
    /// remote-to-local then deletes the local copies.
    ///
    /// Both branches are driven with a DISCONNECTED provider, which needs no
    /// mock: it is itself one of the real failure paths.
    #[tokio::test]
    async fn locked_walk_on_a_disconnected_provider_is_incomplete_not_an_empty_remote() {
        let provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>> = Arc::new(Mutex::new(None));
        let model = ProviderListSessionModel::LockedSingle {
            provider_type: None,
        };

        let (entries, scan, _) = scan_remote_tree_with_provider_lock_checked(
            provider,
            "/remote",
            &ScanOptions::default(),
            &model,
            None,
            None,
        )
        .await;

        assert!(entries.is_empty());
        assert!(
            !scan.is_complete(),
            "a walk that never listed anything is not an empty remote"
        );
        assert!(scan.truncated, "the walk abandoned its queue mid-tree");
    }

    #[test]
    fn a_scan_worker_is_recycled_only_after_a_clean_listing_and_only_if_it_opted_in() {
        assert!(scan_worker_is_reusable(true, true));
        assert!(
            !scan_worker_is_reusable(false, true),
            "a failed listing drops the worker"
        );
        assert!(
            !scan_worker_is_reusable(true, false),
            "HTTP clones keep their per-directory clone"
        );
        assert!(!scan_worker_is_reusable(false, false));
    }

    #[tokio::test]
    async fn clone_pool_walk_counts_a_failed_directory_listing() {
        let provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>> = Arc::new(Mutex::new(None));
        let model = ProviderListSessionModel::HttpClonePool {
            provider_type: crate::providers::ProviderType::S3,
            max_leases: 2,
        };

        let (entries, scan, _) = scan_remote_tree_with_provider_lock_checked(
            provider,
            "/remote",
            &ScanOptions::default(),
            &model,
            None,
            None,
        )
        .await;

        assert!(entries.is_empty());
        assert!(scan.list_errors > 0, "the failed listing must be counted");
        assert!(!scan.is_complete());
    }

    #[tokio::test]
    async fn a_cancelled_remote_walk_is_incomplete() {
        let provider: Arc<Mutex<Option<Box<dyn StorageProvider>>>> = Arc::new(Mutex::new(None));
        let model = ProviderListSessionModel::LockedSingle {
            provider_type: None,
        };
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let (_entries, scan, _) = scan_remote_tree_with_provider_lock_checked(
            provider,
            "/remote",
            &ScanOptions::default(),
            &model,
            Some(cancel),
            None,
        )
        .await;

        assert!(!scan.is_complete(), "a cancelled walk stopped early");
        assert!(scan.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn literal_unix_paths_shared_scan_keeps_distinct_bytes_and_filters() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let entries = [
            (r"back\slash.txt", "literal root filename"),
            ("back/slash.txt", "real subdirectory"),
            (r"dir\name/leaf\name.txt", "literal nested filename"),
            ("dir/name/leaf/name.txt", "real nested directories"),
        ];
        for (rel, bytes) in entries {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }

        let (files, complete, _) =
            scan_local_tree_checked(root.to_str().unwrap(), &ScanOptions::default());
        assert!(complete.is_complete());
        let map: std::collections::HashMap<_, _> = files
            .iter()
            .map(|e| (e.rel_path.as_str(), e.size))
            .collect();
        assert_eq!(map.len(), 4);
        for (rel, bytes) in entries {
            assert_eq!(map.get(rel), Some(&(bytes.len() as u64)), "{rel}");
        }
        let opts = ScanOptions {
            max_depth: Some(2),
            files_from: Some(
                [entries[0].0.to_string(), entries[2].0.to_string()]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        };
        let (files, _, bounds) = scan_local_tree_checked(root.to_str().unwrap(), &opts);
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|e| e.rel_path.contains('\\')));
        assert!(!bounds.unseen.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn literal_unix_paths_shared_boundaries_and_dotdot_names_are_native() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(r"link\name")).unwrap();
        std::fs::create_dir(dir.path().join(r"dir\name")).unwrap();
        std::fs::write(dir.path().join(r"dir\name/deep.txt"), b"deep").unwrap();
        std::fs::write(dir.path().join(r"..\kept"), b"literal").unwrap();
        let opts = ScanOptions {
            max_depth: Some(1),
            ..Default::default()
        };
        let (files, complete, bounds) =
            scan_local_tree_checked(dir.path().to_str().unwrap(), &opts);
        assert!(complete.truncated);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].rel_path, r"..\kept");
        assert!(crate::sync::validate_relative_path(&files[0].rel_path).is_ok());
        assert!(crate::sync::validate_relative_path("../escape").is_err());
        assert!(bounds.links.iter().any(|e| e.rel_path == r"link\name"));
        assert!(bounds.unseen.iter().any(|e| e.rel_path == r"dir\name"));
    }

    #[test]
    fn scan_local_tree_returns_files_with_relative_paths() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.txt"), b"hello").unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/b.txt"), b"world").unwrap();

        let entries = scan_local_tree(root.to_str().unwrap(), &ScanOptions::default());
        let paths: Vec<String> = entries.iter().map(|e| e.rel_path.clone()).collect();
        assert!(paths.contains(&"a.txt".to_string()));
        assert!(paths.contains(&"sub/b.txt".to_string()));
    }

    #[test]
    fn scan_local_tree_honours_excludes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("keep.log"), b"x").unwrap();
        fs::write(root.join("skip.tmp"), b"x").unwrap();

        let opts = ScanOptions {
            exclude_patterns: vec!["*.tmp".to_string()],
            ..Default::default()
        };
        let entries = scan_local_tree(root.to_str().unwrap(), &opts);
        let paths: Vec<String> = entries.iter().map(|e| e.rel_path.clone()).collect();
        assert_eq!(paths, vec!["keep.log"]);
    }

    /// A bulk download stages its files in the destination folder; a scan
    /// running beside it (AeroCloud, a second sync) must not upload them.
    #[test]
    fn scan_local_tree_never_reports_a_download_staging_folder() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("keep.bin"), b"x").unwrap();
        for staging in [
            ".aeroftp-proton-bulk-Ab12Cd",
            ".aeroftp-mega-bulk-Ef34Gh",
            ".aeroftp-proton-dl-0f9e",
            ".aeroftp-name-probe-Ab12",
        ] {
            fs::create_dir(root.join(staging)).unwrap();
            fs::write(root.join(staging).join("keep.bin"), b"partial").unwrap();
        }
        let entries = scan_local_tree(root.to_str().unwrap(), &ScanOptions::default());
        let paths: Vec<String> = entries.iter().map(|e| e.rel_path.clone()).collect();
        assert_eq!(paths, vec!["keep.bin"]);
    }

    #[test]
    fn scan_local_tree_prunes_an_excluded_directory_case_insensitively() {
        // The CLI matched `--exclude node_modules` against the file path and
        // the file name only, so node_modules/pkg/index.js stayed in the sync.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("web/Node_Modules/pkg")).unwrap();
        fs::write(root.join("web/Node_Modules/pkg/index.js"), b"x").unwrap();
        fs::write(root.join("web/app.js"), b"x").unwrap();

        let opts = ScanOptions {
            exclude_patterns: vec!["node_modules".to_string()],
            ..Default::default()
        };
        let entries = scan_local_tree(root.to_str().unwrap(), &opts);
        let paths: Vec<String> = entries.iter().map(|e| e.rel_path.clone()).collect();
        assert_eq!(paths, vec!["web/app.js"]);
    }

    #[test]
    fn an_invalid_exclude_reaching_a_scan_fails_closed() {
        // The CLI rejects an invalid pattern before it scans; a scan that is
        // handed one anyway must exclude everything, never nothing.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.txt"), b"x").unwrap();
        let opts = ScanOptions {
            exclude_patterns: vec!["a[b".to_string()],
            ..Default::default()
        };
        let (entries, completeness, boundaries) =
            scan_local_tree_checked(root.to_str().unwrap(), &opts);
        assert!(entries.is_empty());
        assert!(
            !completeness.is_complete(),
            "an orphan delete must not trust it"
        );
        assert_eq!(boundaries.unbounded, Some("invalid_exclude"));
    }

    #[test]
    fn scan_local_tree_computes_sha256_when_requested() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("hello.txt"), b"hello").unwrap();

        let opts = ScanOptions {
            compute_checksum: true,
            ..Default::default()
        };
        let entries = scan_local_tree(root.to_str().unwrap(), &opts);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].sha256.as_deref(),
            Some("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")
        );
    }

    #[test]
    fn scan_local_tree_respects_files_from_filter() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join("b.txt"), b"b").unwrap();

        let mut files_from = HashSet::new();
        files_from.insert("a.txt".to_string());

        let opts = ScanOptions {
            files_from: Some(files_from),
            ..Default::default()
        };
        let entries = scan_local_tree(root.to_str().unwrap(), &opts);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].rel_path, "a.txt");
    }

    /// The local walk does not follow a symlink, and names the ones that point
    /// at a directory: that subtree was not loaded. A link to a file is passed
    /// over without a name, as before.
    #[cfg(unix)]
    #[test]
    fn scan_local_tree_names_a_symlinked_directory_it_does_not_follow() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/x.txt"), b"x").unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        std::os::unix::fs::symlink("real/x.txt", root.join("file-link.txt")).unwrap();
        let (entries, completeness, boundaries) =
            scan_local_tree_checked(root.to_str().unwrap(), &ScanOptions::default());
        let paths: Vec<_> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["real/x.txt"]);
        assert!(completeness.is_complete());
        assert_eq!(
            boundaries.links,
            vec![SkippedLink {
                rel_path: "link".to_string(),
                link_target: Some("real".to_string()),
                is_dir: Some(true),
            }]
        );
    }

    /// Whether a test that needs a permission mode to hold the process back must
    /// stop here, because the mode did not. Root reads through any mode, so under
    /// root the test is skipped and says why; anywhere else a mode that did not
    /// block is a failure, since the test would pass without observing its case.
    #[cfg(unix)]
    pub(crate) fn mode_did_not_block(blocked: bool, probe: &std::path::Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        if blocked {
            return false;
        }
        let owner = std::fs::metadata(probe).map(|meta| meta.uid()).ok();
        assert_eq!(
            owner,
            Some(0),
            "the mode did not block and the test is not running as root: this filesystem ignores modes, so the test cannot observe its case"
        );
        eprintln!("skipped: running as root, which a permission mode does not hold back");
        true
    }

    /// A directory that is readable but not traversable (0400) lists its names,
    /// and the directory entry even says which are files, but every stat inside
    /// it fails. The file is kept, so it does not read as absent, and the scan is
    /// incomplete, because its size and mtime were never seen. Distinct from an
    /// unreadable directory (000), which fails to list at all.
    #[cfg(unix)]
    #[test]
    fn scan_local_tree_is_incomplete_when_it_cannot_stat_a_listed_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.txt"), b"a").unwrap();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("x.txt"), b"x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o400)).unwrap();
        let stat_blocked = fs::metadata(locked.join("x.txt")).is_err();
        let (entries, completeness, _) =
            scan_local_tree_checked(root.to_str().unwrap(), &ScanOptions::default());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        if mode_did_not_block(stat_blocked, root) {
            return;
        }
        let mut paths: Vec<_> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["a.txt", "locked/x.txt"],
            "the listed file is kept"
        );
        assert!(
            !completeness.is_complete(),
            "a listed file that could not be stat'ed makes the scan incomplete"
        );
    }

    /// A directory the walk cannot open at all (000) makes WalkDir yield an
    /// error that carries the path, and the walk records it as unseen.
    ///
    /// The type it records is unknown, not "directory". That arm is reached for
    /// a listing that failed, where the path is indeed a directory, but also for
    /// a directory entry that could not be built: on a filesystem that needs a
    /// stat to type a child, that child can be a file. One arm, two shapes, so
    /// the walk does not certify a type it did not observe.
    #[cfg(unix)]
    #[test]
    fn scan_local_tree_leaves_the_type_unknown_for_a_path_it_could_not_open() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("a.txt"), b"a").unwrap();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("x.txt"), b"x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let listing_blocked = fs::read_dir(&locked).is_err();
        let (_, completeness, boundaries) =
            scan_local_tree_checked(root.to_str().unwrap(), &ScanOptions::default());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        if mode_did_not_block(listing_blocked, root) {
            return;
        }
        assert!(
            !completeness.is_complete(),
            "a directory that would not open makes the scan incomplete"
        );
        let named: Vec<(&str, Option<bool>)> = boundaries
            .unseen
            .iter()
            .map(|path| (path.rel_path.as_str(), path.is_dir))
            .collect();
        assert_eq!(
            named,
            vec![("locked", None)],
            "the path is named, and its type is left unknown rather than asserted"
        );
    }

    // --- GAP-9f: provider-native recursive listing fast-path ----------

    use crate::providers::RemoteEntry as ProviderEntry;

    fn provider_file(name: &str, path: &str, size: u64) -> ProviderEntry {
        ProviderEntry::file(name.to_string(), path.to_string(), size)
    }

    #[test]
    fn rel_from_abs_strips_the_root_prefix() {
        assert_eq!(
            rel_from_abs("/srv/data/a/b.txt", "/srv/data"),
            Some("a/b.txt".to_string())
        );
        // Trailing slashes on either side are tolerated.
        assert_eq!(
            rel_from_abs("/srv/data/a/b.txt", "/srv/data/"),
            Some("a/b.txt".to_string())
        );
        // A bucket-root scan keeps the whole key.
        assert_eq!(
            rel_from_abs("/photos/x.jpg", "/"),
            Some("photos/x.jpg".to_string())
        );
    }

    #[test]
    fn rel_from_abs_rejects_paths_outside_the_root() {
        assert_eq!(rel_from_abs("/other/x.txt", "/srv/data"), None);
        // The root itself is not a child entry.
        assert_eq!(rel_from_abs("/srv/data", "/srv/data"), None);
    }

    #[test]
    fn adapt_fastpath_entries_derives_nested_relative_paths() {
        let entries = vec![
            provider_file("top.txt", "/root/top.txt", 10),
            provider_file("c.txt", "/root/a/b/c.txt", 20),
            ProviderEntry::directory("a".to_string(), "/root/a".to_string()),
        ];
        let (rows, _, _) =
            adapt_fastpath_entries(entries, "/root", &ScanOptions::default()).unwrap();
        let mut paths: Vec<String> = rows.iter().map(|r| r.rel_path.clone()).collect();
        paths.sort();
        // The directory entry is dropped; both files keep their nesting.
        assert_eq!(paths, vec!["a/b/c.txt".to_string(), "top.txt".to_string()]);
    }

    #[test]
    fn adapt_fastpath_entries_drops_excluded_paths_before_the_depth_limit() {
        // An excluded subtree past the depth limit used to be named as an
        // unseen depth boundary, and an excluded link as a skipped link: both
        // bound (or refuse) a run over paths the user excluded.
        let mut link = provider_file("ln", "/root/node_modules/ln", 0);
        link.is_symlink = true;
        let entries = vec![
            provider_file("keep.txt", "/root/keep.txt", 1),
            provider_file("x.js", "/root/node_modules/a/b/x.js", 1),
            link,
        ];
        let (rows, links, unseen) = adapt_fastpath_entries(
            entries,
            "/root",
            &ScanOptions {
                exclude_patterns: vec!["node_modules".to_string()],
                max_depth: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            rows.iter().map(|r| r.rel_path.as_str()).collect::<Vec<_>>(),
            vec!["keep.txt"]
        );
        assert!(links.is_empty(), "{links:?}");
        assert!(unseen.is_empty(), "{unseen:?}");
    }

    #[test]
    fn adapt_fastpath_entries_honours_exclude_and_files_from_and_cap() {
        let entries = vec![
            provider_file("keep.txt", "/root/keep.txt", 1),
            provider_file("skip.tmp", "/root/skip.tmp", 1),
            provider_file("nested.txt", "/root/sub/nested.txt", 1),
        ];
        let (excluded, _, _) = adapt_fastpath_entries(
            entries.clone(),
            "/root",
            &ScanOptions {
                exclude_patterns: vec!["*.tmp".to_string()],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(excluded.iter().all(|r| !r.rel_path.ends_with(".tmp")));

        let mut files_from = HashSet::new();
        files_from.insert("sub/nested.txt".to_string());
        let (filtered, _, _) = adapt_fastpath_entries(
            entries.clone(),
            "/root",
            &ScanOptions {
                files_from: Some(files_from),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].rel_path, "sub/nested.txt");

        let (capped, _, _) = adapt_fastpath_entries(
            entries,
            "/root",
            &ScanOptions {
                max_entries: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(capped.len(), 1);
    }

    #[test]
    fn adapt_fastpath_entries_bails_when_an_entry_is_outside_the_root() {
        let entries = vec![
            provider_file("ok.txt", "/root/ok.txt", 1),
            provider_file("stray.txt", "/elsewhere/stray.txt", 1),
        ];
        // A key that does not sit under the scan root means the flat listing
        // and the root disagree: the whole fast-path is abandoned.
        assert!(adapt_fastpath_entries(entries, "/root", &ScanOptions::default()).is_none());
    }

    #[test]
    fn adapt_fastpath_entries_drops_symlinks() {
        let mut link = provider_file("link.txt", "/root/link.txt", 0);
        link.is_symlink = true;
        link.link_target = Some("target.txt".to_string());
        let (rows, links, _) = adapt_fastpath_entries(
            vec![link, provider_file("real.txt", "/root/real.txt", 5)],
            "/root",
            &ScanOptions::default(),
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].rel_path, "real.txt");
        // Dropped from the rows, but reported, so a sync can leave it alone.
        assert_eq!(
            links,
            vec![SkippedLink {
                rel_path: "link.txt".to_string(),
                link_target: Some("target.txt".to_string()),
                // The listing said file, and the fast path repeats what it said.
                is_dir: Some(false),
            }]
        );
    }

    /// An in-memory tree for walking tests: `list` answers from a map, every
    /// other operation is unsupported.
    struct TreeProvider {
        dirs: std::collections::HashMap<String, Vec<crate::providers::RemoteEntry>>,
    }

    #[async_trait::async_trait]
    impl StorageProvider for TreeProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "tree".to_string()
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
            path: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            self.dirs
                .get(path)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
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
            Err(ProviderError::NotSupported("upload".to_string()))
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("mkdir".to_string()))
        }
        async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("delete".to_string()))
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir".to_string()))
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rmdir_recursive".to_string()))
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Err(ProviderError::NotSupported("rename".to_string()))
        }
        async fn stat(
            &mut self,
            path: &str,
        ) -> Result<crate::providers::RemoteEntry, ProviderError> {
            Err(ProviderError::NotFound(path.to_string()))
        }
        async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
            Ok(0)
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            Ok(self.dirs.contains_key(path))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("tree".to_string())
        }
    }

    /// GAP-A02 on the shared walker: a symlink that points at a directory is
    /// listed as an entry of its parent but its target is never walked. A
    /// tree that links to its own root would otherwise never finish.
    #[tokio::test]
    async fn a_symlinked_directory_is_listed_but_never_walked() {
        use crate::providers::RemoteEntry;
        let mut loop_link = RemoteEntry::directory("loop".to_string(), "/root".to_string());
        loop_link.is_symlink = true;
        let mut dirs = std::collections::HashMap::new();
        dirs.insert(
            "/root".to_string(),
            vec![
                RemoteEntry::file("a.txt".to_string(), "/root/a.txt".to_string(), 1),
                RemoteEntry::directory("sub".to_string(), "/root/sub".to_string()),
                loop_link,
            ],
        );
        dirs.insert(
            "/root/sub".to_string(),
            vec![RemoteEntry::file(
                "b.txt".to_string(),
                "/root/sub/b.txt".to_string(),
                2,
            )],
        );
        let mut provider: Box<dyn StorageProvider> = Box::new(TreeProvider { dirs });
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            ..ScanOptions::default()
        };
        let (rows, completeness, boundaries) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            scan_remote_tree_checked(&mut provider, "/root", &opts),
        )
        .await
        .expect("a walk that follows the loop never finishes");
        let mut paths: Vec<_> = rows.iter().map(|r| r.rel_path.clone()).collect();
        paths.sort();
        assert_eq!(paths, vec!["a.txt", "sub/b.txt"]);
        assert!(completeness.is_complete());
        // Not walked, and reported, so a sync leaves its path alone.
        assert_eq!(
            boundaries.links,
            vec![SkippedLink {
                rel_path: "loop".to_string(),
                link_target: None,
                is_dir: Some(true),
            }]
        );
    }

    fn link(rel: &str) -> SkippedLink {
        SkippedLink {
            rel_path: rel.to_string(),
            link_target: None,
            // These tests are about what a bound covers, which is a subtree, so
            // the link stands where a directory does.
            is_dir: Some(true),
        }
    }

    /// The bound is the link and everything under it, by path component: a
    /// sibling that merely starts with the same characters is not under it.
    #[test]
    fn link_bound_covers_the_link_and_its_subtree_and_nothing_else() {
        let bound = ScanBound::for_sync(
            "/nonexistent-local-root",
            std::iter::empty(),
            std::iter::empty(),
            &ScanBoundaries::default(),
            ScanBoundaries {
                links: vec![link("a/link")],
                ..ScanBoundaries::default()
            },
        );
        assert!(bound.covers("a/link"));
        assert!(bound.covers("a/link/x.txt"));
        assert!(bound.covers("a/link/deep/y.txt"));
        assert!(!bound.covers("a/link2/x.txt"));
        assert!(!bound.covers("a/linkx.txt"));
        assert!(!bound.covers("a"));
        assert!(!bound.covers("b/a/link/x.txt"));
    }

    /// Requested 275: what the user is told was not synced is every link and
    /// every unread path of either side, once, and a local link with nothing
    /// on the remote under it too, which bounds nothing.
    #[test]
    fn left_out_names_the_links_and_unread_paths_of_both_sides_once() {
        let unread = |rel: &str, reason: &'static str| UnseenPath {
            rel_path: rel.to_string(),
            reason,
            is_dir: Some(true),
        };
        let bound = ScanBound::for_sync(
            "/nonexistent-local-root",
            std::iter::empty(),
            std::iter::empty(),
            &ScanBoundaries::default(),
            ScanBoundaries {
                links: vec![link("remote-link"), link("both")],
                unseen: vec![
                    unread("locked", "unreadable"),
                    unread(".aeroftp-fallback-dl-x", "download_stage"),
                ],
                ..ScanBoundaries::default()
            },
        );
        let local = ScanBoundaries {
            links: vec![link("only-local"), link("both"), link("locked/inside")],
            ..ScanBoundaries::default()
        };
        let named = |paths: Vec<(String, Option<bool>)>| -> Vec<String> {
            paths.into_iter().map(|(path, _)| path).collect()
        };
        assert_eq!(
            named(bound.left_out(&local)),
            ["both", "locked", "only-local", "remote-link"]
        );
        // `album-x` sorts between `album` and what `album` holds.
        let bound = ScanBound::for_sync(
            "/nonexistent-local-root",
            std::iter::empty(),
            std::iter::empty(),
            &ScanBoundaries::default(),
            ScanBoundaries {
                links: ["album/link", "album/deep/link", "album-x", "album2/link"]
                    .map(link)
                    .into(),
                ..ScanBoundaries::default()
            },
        );
        let local = ScanBoundaries {
            links: vec![link("album")],
            ..ScanBoundaries::default()
        };
        assert_eq!(
            named(bound.left_out(&local)),
            ["album", "album-x", "album2/link"],
            "the remote links under a local one were named again"
        );
        assert!(ScanBound::default()
            .left_out(&ScanBoundaries::default())
            .is_empty());
    }

    /// The compare pairs a name the two sides spell in two Unicode forms, so a
    /// path one side bounds leaves out the other spelling, from either side. Two
    /// folders that differ only in the form are two pairs, and the one nobody
    /// bounded is synced.
    #[test]
    fn a_bounded_path_leaves_out_the_other_spelling_of_the_other_side() {
        let (nfc, nfd) = ("caf\u{e9}", "cafe\u{301}");
        let (nfc_file, nfd_file) = (format!("{nfc}/a.txt"), format!("{nfd}/a.txt"));
        let bound = |local_links: Vec<SkippedLink>,
                     remote_links: Vec<SkippedLink>,
                     locals: &[&str],
                     remotes: &[&str]| {
            let of = |links| ScanBoundaries {
                links,
                ..ScanBoundaries::default()
            };
            ScanBound::for_sync(
                "/nonexistent-local-root",
                locals.iter().copied(),
                remotes.iter().copied(),
                &of(local_links),
                of(remote_links),
            )
        };
        let server = bound(vec![], vec![link(nfd)], &[&nfc_file, "b.txt"], &["b.txt"]);
        assert!(server.covers(&nfc_file), "it reads as deleted there");
        assert!(!server.covers("b.txt"));
        let named = server.left_out(&ScanBoundaries::default());
        assert_eq!(named.len(), 1, "named once, as the server has it");
        assert_eq!(named[0].0, nfd);

        let here = bound(vec![link(nfc)], vec![], &["b.txt"], &[&nfd_file, "b.txt"]);
        assert!(here.covers(&nfd_file), "it reads as deleted here");
        assert!(!here.covers("b.txt"));

        let pair = bound(vec![], vec![link(nfd)], &[&nfc_file], &[&nfc_file]);
        assert!(!pair.covers(&nfc_file), "both sides hold this spelling");
        let twins = bound(vec![], vec![link(nfd)], &[&nfc_file, &nfd_file], &[]);
        assert!(twins.covers(&nfd_file) && !twins.covers(&nfc_file));

        // CodeRabbit 5059796770 on #1795: the other form of a name can be ASCII.
        // The Kelvin sign and K are one name to the compare.
        let (kelvin, kelvin_file) = ("\u{212a}", "\u{212a}/a.txt");
        let ascii_here = bound(vec![], vec![link(kelvin)], &["K/a.txt"], &["b.txt"]);
        assert!(ascii_here.covers("K/a.txt"), "it reads as deleted there");
        let ascii_there = bound(vec![], vec![link("K")], &[kelvin_file], &["b.txt"]);
        assert!(ascii_there.covers(kelvin_file), "it reads as deleted there");
        let plain = bound(vec![], vec![link("K")], &["K/a.txt", "b.txt"], &["b.txt"]);
        assert!(plain.covers("K/a.txt") && !plain.covers("b.txt"));
    }

    /// CodeRabbit on #1666 (review 6431368305): a local download stage
    /// folder bounds the remote paths at it and below it, which the local
    /// walks cannot match: a remote file of the stage's own name and a file
    /// under it stay out on both sides instead of reading as remote only. A
    /// local file of a stage-like name, a stage name with no local folder,
    /// and a remote file merely sharing the prefix are compared as usual.
    #[test]
    fn a_local_stage_folder_bounds_the_remote_paths_at_it_and_below() {
        let local = tempfile::tempdir().expect("tempdir");
        let stage = ".aeroftp-fallback-dl-active";
        std::fs::create_dir_all(local.path().join("d").join(stage)).unwrap();
        std::fs::write(local.path().join(".aeroftp-fallback-dl-notes"), b"n").unwrap();
        let at_stage = format!("d/{stage}");
        let under_stage = format!("d/{stage}/partial");
        let remote = [
            at_stage.as_str(),
            under_stage.as_str(),
            ".aeroftp-fallback-dl-notes",
            "e/.aeroftp-fallback-dl-elsewhere",
            "d/.aeroftp-fallback-dl-activex",
        ];
        let bound = ScanBound::for_sync(
            local.path().to_str().unwrap(),
            std::iter::empty(),
            remote.iter().copied(),
            &ScanBoundaries::default(),
            ScanBoundaries::default(),
        );
        assert!(bound.covers(&at_stage));
        assert!(bound.covers(&under_stage));
        assert!(!bound.covers(".aeroftp-fallback-dl-notes"), "a local file");
        assert!(
            !bound.covers("e/.aeroftp-fallback-dl-elsewhere"),
            "no local stage"
        );
        assert!(!bound.covers("d/.aeroftp-fallback-dl-activex"), "a sibling");
        assert!(!bound.covers("d"));
        assert_eq!(
            bound
                .unseen()
                .iter()
                .map(|path| (path.rel_path.as_str(), path.reason))
                .collect::<Vec<_>>(),
            [(at_stage.as_str(), "download_stage")]
        );
    }

    /// The local side of the bound: a path only the remote holds, sitting under
    /// a local symlink the local walk skipped, reveals that link on disk. A
    /// remote-only path with no link above it adds nothing.
    #[cfg(unix)]
    #[test]
    fn link_bound_finds_a_local_link_above_a_path_only_the_remote_holds() {
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(local.path().join("real")).unwrap();
        std::fs::write(local.path().join("real/x.txt"), b"x").unwrap();
        std::os::unix::fs::symlink("real", local.path().join("link")).unwrap();
        let bound = ScanBound::for_sync(
            local.path().to_str().unwrap(),
            ["real/x.txt"],
            ["real/x.txt", "link/x.txt", "other/y.txt"],
            &ScanBoundaries::default(),
            ScanBoundaries::default(),
        );
        assert_eq!(
            bound.links(),
            &[SkippedLink {
                rel_path: "link".to_string(),
                link_target: Some("real".to_string()),
                is_dir: Some(true),
            }]
        );
        assert!(bound.covers("link/x.txt"));
        assert!(!bound.covers("real/x.txt"));
        assert!(!bound.covers("other/y.txt"));
    }

    /// A local symlink that points at a FILE, standing exactly where the remote
    /// holds an entry of the same name.
    ///
    /// The comment that used to sit at this site said the case could not happen,
    /// because a link to a file would be listed as a file and therefore sit in
    /// `local_set`. It is not there: the local walk skips EVERY symlink, links
    /// to files included, so the path never enters `local_set`, this loop offers
    /// the whole path, and the link was recorded as if it stood where a
    /// directory does. The type now comes from the target, which is the only
    /// thing that knows.
    #[cfg(unix)]
    #[test]
    fn link_bound_types_a_local_link_to_a_file_from_its_target() {
        let local = tempfile::tempdir().expect("tempdir");
        std::fs::write(local.path().join("target.txt"), b"x").unwrap();
        std::os::unix::fs::symlink("target.txt", local.path().join("leaf")).unwrap();

        let bound = ScanBound::for_sync(
            local.path().to_str().unwrap(),
            ["target.txt"],
            ["leaf"],
            &ScanBoundaries::default(),
            ScanBoundaries::default(),
        );

        assert_eq!(
            bound.links(),
            &[SkippedLink {
                rel_path: "leaf".to_string(),
                link_target: Some("target.txt".to_string()),
                is_dir: Some(false),
            }],
            "a link to a file is not a directory position"
        );
        assert!(
            bound.covers("leaf"),
            "the path is still bounded: what the link stands for was not read either"
        );
    }

    /// A link whose target does not resolve. Nothing on disk can say what it
    /// stands for, so the type is unknown rather than assumed, and a consumer
    /// that needs it has to refuse the path instead of guessing.
    #[cfg(unix)]
    #[test]
    fn link_bound_leaves_the_type_unknown_when_the_target_does_not_resolve() {
        let local = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink("nowhere", local.path().join("dangling")).unwrap();

        let bound = ScanBound::for_sync(
            local.path().to_str().unwrap(),
            [],
            ["dangling"],
            &ScanBoundaries::default(),
            ScanBoundaries::default(),
        );

        assert_eq!(
            bound.links(),
            &[SkippedLink {
                rel_path: "dangling".to_string(),
                link_target: Some("nowhere".to_string()),
                is_dir: None,
            }],
            "an unresolved target leaves the type unknown, not false and not true"
        );
    }

    /// Applied to a sync scan, the bound drops what it covers on both sides and
    /// leaves every other entry alone.
    #[test]
    fn link_bound_apply_drops_covered_entries_on_both_sides() {
        let local_entry = |rel: &str| LocalEntry {
            rel_path: rel.to_string(),
            size: 1,
            mtime: None,
            sha256: None,
        };
        let remote_entry = |rel: &str| RemoteEntry {
            rel_path: rel.to_string(),
            size: 1,
            mtime: None,
            checksum_alg: None,
            checksum_hex: None,
        };
        let mut locals = vec![local_entry("a.txt"), local_entry("link/x.txt")];
        let mut remotes = vec![remote_entry("a.txt"), remote_entry("link")];
        let bound = ScanBound::apply(
            "/nonexistent-local-root",
            &mut locals,
            &mut remotes,
            &ScanBoundaries::default(),
            ScanBoundaries {
                links: vec![link("link")],
                ..ScanBoundaries::default()
            },
        );
        assert_eq!(bound.links().len(), 1);
        let local_paths: Vec<_> = locals.iter().map(|e| e.rel_path.as_str()).collect();
        let remote_paths: Vec<_> = remotes.iter().map(|e| e.rel_path.as_str()).collect();
        assert_eq!(local_paths, vec!["a.txt"]);
        assert_eq!(remote_paths, vec!["a.txt"]);
    }

    /// The local side of the bound when the local tree cannot be read: a link
    /// inside a directory that is readable but not traversable (0400) fails its
    /// lstat with a permission error, not with absence. Its path is left out on
    /// both sides instead of being taken as absent, which left the remote files
    /// under it free to be planned for deletion.
    #[cfg(unix)]
    #[test]
    fn link_bound_protects_a_local_prefix_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("real")).unwrap();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        std::os::unix::fs::symlink("../real", locked.join("link")).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o400)).unwrap();
        let blocked = fs::symlink_metadata(locked.join("link")).is_err();
        let bound = ScanBound::for_sync(
            root.to_str().unwrap(),
            std::iter::empty(),
            ["locked/link/x.txt"],
            &ScanBoundaries::default(),
            ScanBoundaries::default(),
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        if mode_did_not_block(blocked, root) {
            return;
        }
        assert!(
            bound.covers("locked/link/x.txt"),
            "a prefix that cannot be read is left out, not taken as absent"
        );
        assert_eq!(
            bound.unseen(),
            &[UnseenPath {
                rel_path: "locked/link".to_string(),
                reason: "unreadable",
                is_dir: Some(true),
            }]
        );
    }

    /// A symlink the local walk lists but cannot resolve, because it sits in a
    /// 0400 directory: what it points at is unknown, so the scan is incomplete.
    #[cfg(unix)]
    #[test]
    fn scan_local_tree_is_incomplete_when_it_cannot_resolve_a_listed_link() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("real")).unwrap();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        std::os::unix::fs::symlink("../real", locked.join("link")).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o400)).unwrap();
        let blocked = fs::metadata(locked.join("link")).is_err();
        let (_, completeness, _) =
            scan_local_tree_checked(root.to_str().unwrap(), &ScanOptions::default());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        if mode_did_not_block(blocked, root) {
            return;
        }
        assert!(
            !completeness.is_complete(),
            "a listed link that could not be resolved makes the scan incomplete"
        );
    }

    /// Skipped links count against the scan's entry cap like entries do: a
    /// directory holding many links and few files must not grow the link list
    /// without bound, and a scan cut off at the cap says so.
    #[tokio::test]
    async fn a_scan_counts_skipped_links_against_its_entry_cap() {
        use crate::providers::RemoteEntry;
        let mut listing = vec![RemoteEntry::file(
            "a.txt".to_string(),
            "/root/a.txt".to_string(),
            1,
        )];
        for i in 0..5 {
            let mut link = RemoteEntry::directory(format!("link{i}"), format!("/root/link{i}"));
            link.is_symlink = true;
            listing.push(link);
        }
        let mut provider: Box<dyn StorageProvider> = Box::new(TreeProvider {
            dirs: std::collections::HashMap::from([("/root".to_string(), listing)]),
        });
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            max_entries: Some(3),
            ..ScanOptions::default()
        };
        let (_rows, completeness, boundaries) =
            scan_remote_tree_checked(&mut provider, "/root", &opts).await;
        assert!(
            !completeness.is_complete(),
            "a scan cut off at the cap is not complete"
        );
        assert!(
            boundaries.links.len() <= 3,
            "the links stay within the cap, got {}",
            boundaries.links.len()
        );
        assert_eq!(
            boundaries.unbounded,
            Some("entry_cap"),
            "the part cut off has no name, so a sync must refuse rather than bound it"
        );
    }

    /// A directory the walk reaches at its depth limit is not listed; the scan
    /// names it, so a sync can leave what it might hold alone on both sides.
    #[tokio::test]
    async fn a_directory_at_the_depth_limit_is_reported_unseen() {
        use crate::providers::RemoteEntry;
        let mut provider: Box<dyn StorageProvider> = Box::new(TreeProvider {
            dirs: std::collections::HashMap::from([
                (
                    "/root".to_string(),
                    vec![
                        RemoteEntry::file("a.txt".to_string(), "/root/a.txt".to_string(), 1),
                        RemoteEntry::directory("d1".to_string(), "/root/d1".to_string()),
                    ],
                ),
                (
                    "/root/d1".to_string(),
                    vec![RemoteEntry::file(
                        "x.txt".to_string(),
                        "/root/d1/x.txt".to_string(),
                        1,
                    )],
                ),
            ]),
        });
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            max_depth: Some(1),
            ..ScanOptions::default()
        };
        let (rows, completeness, boundaries) =
            scan_remote_tree_checked(&mut provider, "/root", &opts).await;
        let paths: Vec<_> = rows.iter().map(|r| r.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt"]);
        assert!(completeness.truncated);
        assert_eq!(
            boundaries.unseen,
            vec![UnseenPath {
                rel_path: "d1".to_string(),
                reason: "depth_limit",
                is_dir: Some(true),
            }]
        );
        assert_eq!(
            boundaries.unbounded, None,
            "a named gap can be bounded around"
        );
    }

    /// The bound knows the directories above every bounded path, and only those.
    #[test]
    fn scan_bound_knows_the_directories_above_a_bounded_path() {
        let bound = ScanBound::for_sync(
            "/nonexistent-local-root",
            std::iter::empty(),
            std::iter::empty(),
            &ScanBoundaries::default(),
            ScanBoundaries {
                links: vec![link("a/b/link")],
                ..ScanBoundaries::default()
            },
        );
        assert!(bound.holds_bounded_paths("a"));
        assert!(bound.holds_bounded_paths("a/b"));
        assert!(
            !bound.holds_bounded_paths("a/b/link"),
            "the bounded path itself is covered, not above"
        );
        assert!(!bound.holds_bounded_paths("c"));
    }

    /// A scan that missed a part of the tree it cannot name leaves nothing to
    /// bound around: the bound refuses the run and says which side and why. Each
    /// gap comes from a real walk, not from a field set by hand: a cancel, a root
    /// that does not list, a depth limit at the root, the entry cap and a lost
    /// session on the remote side, a depth limit at the root on the local side.
    #[tokio::test]
    async fn scan_bound_refuses_a_run_a_scan_could_not_bound() {
        let refusal_for = |local: &ScanBoundaries, remote: ScanBoundaries| {
            ScanBound::for_sync(
                "/nonexistent-local-root",
                std::iter::empty(),
                std::iter::empty(),
                local,
                remote,
            )
            .refusal()
            .map(str::to_string)
        };
        let off_fast_path = |max_depth, max_entries| ScanOptions {
            disable_recursive_fastpath: true,
            max_depth,
            max_entries,
            ..ScanOptions::default()
        };
        let (tree, cancel) = tree_cancelled_on_its_last_listing(true);
        let cancelled = walk_tree(tree, Some(cancel)).await.2;
        let mut unlisted = WalkTreeProvider::new(std::collections::HashMap::new(), false);
        unlisted.unlistable.insert("/root".to_string());
        let unlisted = walk_tree(unlisted, None).await.2;
        let (tree, _) = tree_cancelled_on_its_last_listing(false);
        let at_root = walk_tree_with(tree, off_fast_path(Some(0), None), None)
            .await
            .2;
        let (tree, _) = tree_cancelled_on_its_last_listing(false);
        let capped = walk_tree_with(tree, off_fast_path(None, Some(1)), None)
            .await
            .2;
        let disconnected: Arc<Mutex<Option<Box<dyn StorageProvider>>>> = Arc::new(Mutex::new(None));
        let lost = scan_remote_tree_with_provider_lock_checked(
            disconnected,
            "/root",
            &ScanOptions::default(),
            &ProviderListSessionModel::LockedSingle {
                provider_type: None,
            },
            None,
            None,
        )
        .await
        .2;
        for (remote, reason) in [
            (cancelled, "cancelled"),
            (unlisted, "list_error"),
            (at_root, "depth_limit"),
            (capped, "entry_cap"),
            (lost, "scan_session_lost"),
        ] {
            let refusal = refusal_for(&ScanBoundaries::default(), remote)
                .unwrap_or_else(|| panic!("{reason}: an unnamed gap refuses the run"));
            assert!(
                refusal.contains("remote") && refusal.contains(reason),
                "{refusal}"
            );
        }
        let tmp = tempdir().unwrap();
        let local =
            scan_local_tree_checked(tmp.path().to_str().unwrap(), &off_fast_path(Some(0), None)).2;
        let refusal =
            refusal_for(&local, ScanBoundaries::default()).expect("a local gap refuses the run");
        assert!(
            refusal.contains("local") && refusal.contains("depth_limit"),
            "{refusal}"
        );
        assert_eq!(
            refusal_for(&ScanBoundaries::default(), ScanBoundaries::default()),
            None
        );
    }

    /// An in-memory tree either walk can be driven through: with `pool` it lists
    /// on independent clones, otherwise on one locked session. It can hold a
    /// directory that exists and does not list, raise a cancel flag while it
    /// lists one directory, and it counts the remote writes a run attempts.
    pub(crate) struct WalkTreeProvider {
        pub(crate) dirs: std::collections::HashMap<String, Vec<crate::providers::RemoteEntry>>,
        /// Directories that exist and do not list: `list` fails with `NotFound`,
        /// which is how a provider that cannot tell an unreadable directory from
        /// a missing one reports it (SFTP did for every listing failure until it
        /// kept `NotFound` for `NO_SUCH_FILE`), while `stat` finds them.
        pub(crate) unlistable: std::collections::HashSet<String>,
        /// Directories whose `list` fails with `ConnectionLost`. A walk can
        /// meet this after an earlier business error on another directory.
        pub(crate) transport_lost: std::collections::HashSet<String>,
        /// Directories whose `exists` check itself fails (permission, I/O).
        /// Distinct from `unlistable`: that path answers `Ok(true)`, this one
        /// answers `Err`, which is how SFTP must report a root under a parent
        /// the account cannot traverse.
        pub(crate) exists_denied: std::collections::HashSet<String>,
        /// The directory whose listing raises `cancel`, the way a user's cancel
        /// lands in the middle of a listing.
        pub(crate) cancel_on: Option<String>,
        pub(crate) cancel: Arc<std::sync::atomic::AtomicBool>,
        /// Uploads, directory creations, deletes and renames attempted.
        pub(crate) writes: Arc<std::sync::atomic::AtomicUsize>,
        pub(crate) pool: bool,
        /// The folder `cd` last entered, which `list(".")` lists.
        pub(crate) cwd: String,
        /// Every file read through `download` or `download_to_bytes`.
        pub(crate) reads: Arc<std::sync::Mutex<Vec<String>>>,
        /// Paths `stat` reports missing even though `list` has them. An S3
        /// prefix is a folder to `list` and `NotFound` to `HEAD`.
        pub(crate) stat_misses: std::collections::HashSet<String>,
        pub(crate) events: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        pub(crate) record_checksums: bool,
        /// What the user saves on this computer while the first file is being
        /// downloaded: a path and its bytes.
        pub(crate) saved_meanwhile: Vec<(std::path::PathBuf, Vec<u8>)>,
        /// A download takes its name through `AtomicFile`, as the real ones do.
        pub(crate) publishes: bool,
        /// The local path of every `download`.
        pub(crate) staged: Arc<std::sync::Mutex<Vec<String>>>,
        /// The Stop a user presses while a file is being downloaded.
        pub(crate) stop: Option<tokio_util::sync::CancellationToken>,
    }

    impl WalkTreeProvider {
        pub(crate) fn new(
            dirs: std::collections::HashMap<String, Vec<crate::providers::RemoteEntry>>,
            pool: bool,
        ) -> Self {
            Self {
                dirs,
                unlistable: std::collections::HashSet::new(),
                transport_lost: std::collections::HashSet::new(),
                exists_denied: std::collections::HashSet::new(),
                cancel_on: None,
                cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                pool,
                cwd: "/".to_string(),
                reads: Arc::default(),
                stat_misses: std::collections::HashSet::new(),
                events: Arc::default(),
                record_checksums: false,
                saved_meanwhile: Vec::new(),
                publishes: false,
                staged: Arc::default(),
                stop: None,
            }
        }

        /// The listing of `path`, taken as a server takes a path: `.` is the
        /// working folder, and a path is looked up by its identity, so
        /// `/root/d1/..` lists `/root`.
        fn listing_of(&self, path: &str) -> Option<&Vec<crate::providers::RemoteEntry>> {
            let path = if path == "." { self.cwd.as_str() } else { path };
            self.dirs
                .get(path)
                .or_else(|| self.dirs.get(&crate::sync_core::walk_path_key(path)))
        }

        /// The file `path` names, if a listing holds it: every file reads
        /// `data`.
        fn read(&self, path: &str) -> Result<Vec<u8>, ProviderError> {
            let key = crate::sync_core::walk_path_key(path);
            let held =
                self.dirs.values().flatten().any(|entry| {
                    !entry.is_dir && crate::sync_core::walk_path_key(&entry.path) == key
                });
            if !held {
                return Err(ProviderError::NotFound(path.to_string()));
            }
            self.reads.lock().unwrap().push(key);
            Ok(b"data".to_vec())
        }

        fn count_write(&self) -> Result<(), ProviderError> {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for WalkTreeProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            crate::providers::ProviderType::Sftp
        }
        fn display_name(&self) -> String {
            "walk-tree".to_string()
        }
        fn list_executor_kind(&self) -> crate::providers::ProviderListExecutorKind {
            if self.pool {
                crate::providers::ProviderListExecutorKind::HttpClonePool
            } else {
                crate::providers::ProviderListExecutorKind::LockedSingle
            }
        }
        fn list_executor_max_sessions(&self) -> u16 {
            1
        }
        fn clone_for_list(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
            if !self.pool {
                return Err(ProviderError::NotSupported("clone_for_list".to_string()));
            }
            Ok(Box::new(Self {
                dirs: self.dirs.clone(),
                unlistable: self.unlistable.clone(),
                transport_lost: self.transport_lost.clone(),
                exists_denied: self.exists_denied.clone(),
                cancel_on: self.cancel_on.clone(),
                cancel: Arc::clone(&self.cancel),
                writes: Arc::clone(&self.writes),
                pool: true,
                cwd: self.cwd.clone(),
                reads: Arc::clone(&self.reads),
                stat_misses: self.stat_misses.clone(),
                events: self.events.clone(),
                record_checksums: self.record_checksums,
                saved_meanwhile: self.saved_meanwhile.clone(),
                publishes: self.publishes,
                staged: self.staged.clone(),
                stop: self.stop.clone(),
            }))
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
            path: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            self.events
                .lock()
                .unwrap()
                .push(("list".into(), path.into()));
            if self.cancel_on.as_deref() == Some(path) {
                self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if self.transport_lost.contains(path) {
                return Err(ProviderError::ConnectionLost(format!(
                    "broken pipe: {path}"
                )));
            }
            if self.unlistable.contains(path) {
                return Err(ProviderError::NotFound(format!(
                    "Failed to list directory: {path}"
                )));
            }
            self.listing_of(path)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".to_string())
        }
        async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
            self.cwd = crate::sync_core::walk_path_key(path);
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            remote_path: &str,
            local_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.events
                .lock()
                .unwrap()
                .push(("download".into(), remote_path.into()));
            let data = self.read(remote_path)?;
            self.staged.lock().unwrap().push(local_path.into());
            if let Some(stop) = &self.stop {
                stop.cancel();
            }
            for (path, bytes) in std::mem::take(&mut self.saved_meanwhile) {
                std::fs::write(path, bytes).expect("setup: the user's save");
            }
            if self.publishes {
                let mut file = crate::providers::atomic_write::AtomicFile::new(local_path)
                    .await
                    .map_err(ProviderError::IoError)?;
                file.write_all(&data)
                    .await
                    .map_err(ProviderError::IoError)?;
                return file.commit().await.map_err(ProviderError::IoError);
            }
            std::fs::write(local_path, data).map_err(|e| ProviderError::Other(e.to_string()))
        }
        async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
            self.read(remote_path)
        }
        async fn upload(
            &mut self,
            _local_path: &str,
            remote_path: &str,
            _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.events
                .lock()
                .unwrap()
                .push(("upload".into(), remote_path.into()));
            self.count_write()
        }
        async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            self.count_write()
        }
        async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
            self.events
                .lock()
                .unwrap()
                .push(("delete".into(), path.into()));
            self.count_write()
        }
        async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
            self.count_write()
        }
        async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
            self.count_write()
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            self.count_write()
        }
        async fn stat(
            &mut self,
            path: &str,
        ) -> Result<crate::providers::RemoteEntry, ProviderError> {
            if self.stat_misses.contains(path) {
                return Err(ProviderError::NotFound(path.to_string()));
            }
            if self.dirs.contains_key(path) || self.unlistable.contains(path) {
                let name = path.rsplit('/').next().unwrap_or(path).to_string();
                Ok(crate::providers::RemoteEntry::directory(
                    name,
                    path.to_string(),
                ))
            } else {
                Err(ProviderError::NotFound(path.to_string()))
            }
        }
        async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
            Ok(0)
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            if self.exists_denied.contains(path) {
                return Err(ProviderError::PermissionDenied(path.to_string()));
            }
            Ok(self.dirs.contains_key(path) || self.unlistable.contains(path))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn supports_checksum(&self) -> bool {
            self.record_checksums
        }
        async fn checksum_for(
            &mut self,
            path: &str,
            _algorithm: &str,
        ) -> Result<HashMap<String, String>, ProviderError> {
            self.events
                .lock()
                .unwrap()
                .push(("checksum".into(), path.into()));
            Ok(HashMap::from([("sha256".into(), "ab".repeat(32))]))
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("walk-tree".to_string())
        }
    }

    /// A defective listing under `/root`, for the walks that live outside
    /// this module. `/root` holds `a.txt` and the folder `d1` holding `b.txt`
    /// (`d1` only where `dirs` says so); the defect adds one entry whose
    /// name and path both lead somewhere a walk of `/root` must not go, so
    /// a walk that follows `RemoteEntry::path` and one that builds each path
    /// from the parent and the name meet the same defect. Every file holds
    /// `data` (4 bytes).
    pub(crate) struct StrayListing {
        pub(crate) case: &'static str,
        pub(crate) dirs: std::collections::HashMap<String, Vec<crate::providers::RemoteEntry>>,
        /// The files under `/root`, relative to it.
        pub(crate) files: &'static [&'static str],
        /// The folders under `/root`, relative to it.
        pub(crate) folders: &'static [&'static str],
        /// How many entries a walk of `/root` must refuse: folders it must
        /// not list, and files it must not count, copy or delete.
        pub(crate) refused: usize,
    }

    impl StrayListing {
        pub(crate) fn provider(&self) -> WalkTreeProvider {
            WalkTreeProvider::new(self.dirs.clone(), false)
        }

        /// The files under `/root` as absolute paths, sorted.
        pub(crate) fn file_paths(&self) -> Vec<String> {
            let mut paths: Vec<String> = self.files.iter().map(|f| format!("/root/{f}")).collect();
            paths.sort();
            paths
        }
    }

    /// `/root` with a real folder and a link to a folder, one file in each.
    pub(crate) fn folder_link_listing() -> WalkTreeProvider {
        use crate::providers::RemoteEntry;
        let file = |path: &str| RemoteEntry::file("f.txt".to_string(), path.to_string(), 4);
        let dir = |name: &str| RemoteEntry::directory(name.to_string(), format!("/root/{name}"));
        let mut link = dir("link");
        link.is_symlink = true;
        link.link_target = Some("/etc".to_string());
        WalkTreeProvider::new(
            std::collections::HashMap::from([
                ("/root".to_string(), vec![dir("real"), link]),
                ("/root/real".to_string(), vec![file("/root/real/f.txt")]),
                ("/root/link".to_string(), vec![file("/root/link/f.txt")]),
            ]),
            false,
        )
    }

    /// The six defects: a folder listed inside itself (Swift's old
    /// listing), a folder listed as `/` (ImageKit's), a folder named twice,
    /// a file named twice, a folder outside the root and a file outside the
    /// root. The two named twice are walked once; the others are refused.
    pub(crate) fn stray_listings() -> Vec<StrayListing> {
        fn file(name: &str, path: &str) -> crate::providers::RemoteEntry {
            crate::providers::RemoteEntry::file(name.to_string(), path.to_string(), 4)
        }
        fn dir(name: &str, path: &str) -> crate::providers::RemoteEntry {
            crate::providers::RemoteEntry::directory(name.to_string(), path.to_string())
        }
        let tree = |listings: Vec<(&str, Vec<crate::providers::RemoteEntry>)>| {
            listings
                .into_iter()
                .map(|(path, entries)| (path.to_string(), entries))
                .collect::<std::collections::HashMap<_, _>>()
        };
        let a = || file("a.txt", "/root/a.txt");
        let d1 = || dir("d1", "/root/d1");
        let b = || file("b.txt", "/root/d1/b.txt");
        vec![
            StrayListing {
                case: "a folder listed inside itself",
                dirs: tree(vec![
                    ("/root", vec![a(), d1()]),
                    ("/root/d1", vec![dir("../d1", "/root/d1"), b()]),
                ]),
                files: &["a.txt", "d1/b.txt"],
                folders: &["d1"],
                refused: 1,
            },
            StrayListing {
                case: "a folder listed as /",
                dirs: tree(vec![
                    ("/root", vec![a(), dir("d1/../..", "/")]),
                    ("/", vec![dir("root", "/root"), file("top.txt", "/top.txt")]),
                ]),
                files: &["a.txt"],
                folders: &[],
                refused: 1,
            },
            StrayListing {
                case: "a folder named twice",
                dirs: tree(vec![
                    ("/root", vec![a(), d1(), d1()]),
                    ("/root/d1", vec![b()]),
                ]),
                files: &["a.txt", "d1/b.txt"],
                folders: &["d1"],
                refused: 0,
            },
            StrayListing {
                case: "a file named twice",
                dirs: tree(vec![
                    ("/root", vec![a(), a(), d1()]),
                    ("/root/d1", vec![b()]),
                ]),
                files: &["a.txt", "d1/b.txt"],
                folders: &["d1"],
                refused: 0,
            },
            StrayListing {
                case: "a folder outside the root",
                dirs: tree(vec![
                    ("/root", vec![a(), dir("up/../../elsewhere", "/elsewhere")]),
                    ("/elsewhere", vec![file("big.bin", "/elsewhere/big.bin")]),
                ]),
                files: &["a.txt"],
                folders: &[],
                refused: 1,
            },
            StrayListing {
                case: "a file outside the root",
                dirs: tree(vec![
                    ("/root", vec![a(), d1(), file("../keep.txt", "/keep.txt")]),
                    ("/root/d1", vec![b()]),
                ]),
                files: &["a.txt", "d1/b.txt"],
                folders: &["d1"],
                refused: 1,
            },
        ]
    }

    /// `a.txt` at the root and one directory `d1` holding `x.txt`, the last
    /// directory the walk lists; the cancel lands while it lists `d1`.
    pub(crate) fn tree_cancelled_on_its_last_listing(
        pool: bool,
    ) -> (WalkTreeProvider, Arc<std::sync::atomic::AtomicBool>) {
        use crate::providers::RemoteEntry;
        let mut tree = WalkTreeProvider::new(
            std::collections::HashMap::from([
                (
                    "/root".to_string(),
                    vec![
                        RemoteEntry::file("a.txt".to_string(), "/root/a.txt".to_string(), 1),
                        RemoteEntry::directory("d1".to_string(), "/root/d1".to_string()),
                    ],
                ),
                (
                    "/root/d1".to_string(),
                    vec![RemoteEntry::file(
                        "x.txt".to_string(),
                        "/root/d1/x.txt".to_string(),
                        1,
                    )],
                ),
            ]),
            pool,
        );
        tree.cancel_on = Some("/root/d1".to_string());
        let cancel = Arc::clone(&tree.cancel);
        (tree, cancel)
    }

    /// Walk `/root` of `tree` off the fast path, on the walk its `pool` flag
    /// selects.
    async fn walk_tree(
        tree: WalkTreeProvider,
        cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            ..ScanOptions::default()
        };
        walk_tree_with(tree, opts, cancel).await
    }

    /// [`walk_tree`] with the scan options given.
    async fn walk_tree_with(
        tree: WalkTreeProvider,
        opts: ScanOptions,
        cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
        let pool = tree.pool;
        let holder: Arc<Mutex<Option<Box<dyn StorageProvider>>>> =
            Arc::new(Mutex::new(Some(Box::new(tree))));
        let model =
            crate::provider_transfer_executor::resolve_provider_list_session_model(&holder, 1)
                .await;
        assert_eq!(
            model.is_clone_pool(),
            pool,
            "the walk under test (pool={pool})"
        );
        scan_remote_tree_with_provider_lock_checked(holder, "/root", &opts, &model, cancel, None)
            .await
    }

    /// Used-storage scans keep only sums. Counts must still spend the cap,
    /// and the final observer update must include every accepted file even
    /// when no progress interval elapsed. Exercise both listing models.
    #[tokio::test]
    async fn remote_totals_only_keeps_counts_and_caps_without_retaining_files() {
        struct Totals(std::sync::Mutex<(usize, usize, u64)>);
        impl DagObserver for Totals {
            fn on_scan_totals(&self, files: usize, dirs: usize, bytes: u64) {
                *self.0.lock().unwrap() = (files, dirs, bytes);
            }
        }
        for pool in [false, true] {
            for cap in [3, 100] {
                for totals_only in [false, true] {
                    let tree = WalkTreeProvider::new(
                        HashMap::from([
                            (
                                "/root".into(),
                                vec![
                                    provider_file("a", "/root/a", 7),
                                    crate::providers::RemoteEntry::directory(
                                        "child".into(),
                                        "/root/child".into(),
                                    ),
                                ],
                            ),
                            (
                                "/root/child".into(),
                                vec![
                                    provider_file("b", "/root/child/b", 11),
                                    provider_file("c", "/root/child/c", 13),
                                ],
                            ),
                        ]),
                        pool,
                    );
                    let holder: Arc<Mutex<Option<Box<dyn StorageProvider>>>> =
                        Arc::new(Mutex::new(Some(Box::new(tree))));
                    let model =
                        crate::provider_transfer_executor::resolve_provider_list_session_model(
                            &holder, 4,
                        )
                        .await;
                    let totals = Totals(std::sync::Mutex::new((0, 0, 0)));
                    let opts = ScanOptions {
                        remote_totals_only: totals_only,
                        disable_recursive_fastpath: true,
                        max_entries: Some(cap),
                        count_dirs_against_cap: true,
                        ..Default::default()
                    };
                    let (rows, completeness, boundaries) =
                        scan_remote_tree_with_provider_lock_checked(
                            holder,
                            "/root",
                            &opts,
                            &model,
                            None,
                            Some(&totals),
                        )
                        .await;
                    let expected = if cap == 3 { (2, 1, 18) } else { (3, 1, 31) };
                    assert_eq!(
                        *totals.0.lock().unwrap(),
                        expected,
                        "pool={pool}, cap={cap}"
                    );
                    assert_eq!(rows.len(), if totals_only { 0 } else { expected.0 });
                    assert_eq!(completeness.truncated, cap == 3);
                    assert_eq!(
                        boundaries.unbounded,
                        if cap == 3 { Some("entry_cap") } else { None }
                    );
                }
            }
        }
    }

    /// A cancel that lands while the walk lists its last directory used to be
    /// lost: the listing broke off, returned what it had as a success, and the
    /// loop ended before its next cancel check, so the scan looked complete and
    /// a sync could read the unlisted files as deleted. On both walks the scan
    /// must come back incomplete with a gap it cannot name, which refuses the
    /// run before anything is planned.
    #[tokio::test]
    async fn a_scan_cancelled_during_its_last_listing_refuses_the_run() {
        for pool in [false, true] {
            let (tree, cancel) = tree_cancelled_on_its_last_listing(pool);
            let (rows, completeness, boundaries) = walk_tree(tree, Some(cancel)).await;
            assert!(
                !completeness.is_complete(),
                "a cancelled scan is not complete (pool={pool})"
            );
            assert_eq!(
                boundaries.unbounded,
                Some("cancelled"),
                "what a cancelled scan missed has no name (pool={pool})"
            );
            let bound = ScanBound::for_sync(
                "/nonexistent-local-root",
                std::iter::empty(),
                rows.iter().map(|row| row.rel_path.as_str()),
                &ScanBoundaries::default(),
                boundaries,
            );
            assert!(
                bound.refusal().is_some(),
                "the run is refused, so no copy or delete is planned (pool={pool})"
            );
        }
    }

    /// A root that exists and does not list hides the whole tree: there is no
    /// path to bound a run around, so the gap has no name and the run is
    /// refused. It lists as `NotFound` and stats as a directory, the way an
    /// unreadable directory looks on a provider that reports it as missing.
    #[tokio::test]
    async fn a_root_that_exists_and_does_not_list_refuses_the_run() {
        for pool in [false, true] {
            let mut tree = WalkTreeProvider::new(std::collections::HashMap::new(), pool);
            tree.unlistable.insert("/root".to_string());
            let (rows, completeness, boundaries) = walk_tree(tree, None).await;
            assert!(rows.is_empty(), "(pool={pool})");
            assert!(!completeness.is_complete(), "(pool={pool})");
            assert_eq!(
                boundaries.unbounded,
                Some("list_error"),
                "an unlisted root is a gap with no name (pool={pool})"
            );
        }
    }

    /// An invalid exclude list reaching a remote scan excludes everything and
    /// says so on BOTH walks: the pooled walk used to skip every entry and
    /// report the empty result as a complete scan, which reads every
    /// destination file as an orphan to delete.
    #[tokio::test]
    async fn an_invalid_exclude_reaching_a_remote_scan_fails_closed_on_both_walks() {
        for pool in [false, true] {
            let tree = WalkTreeProvider::new(
                std::collections::HashMap::from([(
                    "/root".to_string(),
                    vec![provider_file("a.txt", "/root/a.txt", 1)],
                )]),
                pool,
            );
            let opts = ScanOptions {
                exclude_patterns: vec!["a[b".to_string()],
                ..ScanOptions::default()
            };
            let (rows, completeness, boundaries) = walk_tree_with(tree, opts, None).await;
            assert!(rows.is_empty(), "(pool={pool})");
            assert!(
                !completeness.is_complete(),
                "an orphan delete must not trust it (pool={pool})"
            );
            assert_eq!(
                boundaries.unbounded,
                Some("invalid_exclude"),
                "(pool={pool})"
            );
        }
    }

    /// G51: a root whose `exists` check fails (permission on a parent the
    /// account cannot traverse) must not be read as missing. `root_is_absent`
    /// takes only `Ok(false)` as absence; any other answer leaves the root a
    /// gap, so a run that reads from it is refused as an incomplete scan
    /// rather than as `source_root_missing`.
    #[tokio::test]
    async fn a_root_whose_exists_check_fails_is_a_gap_not_a_missing_source() {
        for pool in [false, true] {
            let mut tree = WalkTreeProvider::new(std::collections::HashMap::new(), pool);
            tree.exists_denied.insert("/root".to_string());
            let (rows, completeness, boundaries) = walk_tree(tree, None).await;
            assert!(rows.is_empty(), "(pool={pool})");
            assert!(!completeness.is_complete(), "(pool={pool})");
            assert!(
                !boundaries.root_missing,
                "a permission failure is not a missing source (pool={pool})"
            );
            assert_eq!(
                boundaries.unbounded,
                Some("list_error"),
                "the root stays a gap with no name (pool={pool})"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_walk_prunes_a_stage_with_a_non_utf8_suffix() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let stage = root
            .path()
            .join(std::ffi::OsStr::from_bytes(b".aeroftp-fallback-dl-\xff"));
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("partial"), b"pending").unwrap();
        std::fs::write(root.path().join(".aeroftp-fallback-dl-note"), b"published").unwrap();
        let (files, health, _) =
            scan_local_tree_checked(root.path().to_str().unwrap(), &ScanOptions::default());
        assert!(health.is_complete());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].rel_path, ".aeroftp-fallback-dl-note");
    }

    /// A root that does not exist prints no "failed to list" warning: the
    /// caller names it as a new destination or a missing source. Any other
    /// directory that did not list still warns.
    #[test]
    fn a_missing_scan_root_prints_no_listing_warning() {
        let failure = |root_absent| RemoteScanFailure {
            rel_prefix: String::new(),
            message: "failed to list /root/: Path not found: /root".to_string(),
            root_absent,
            transport: false,
        };
        assert_eq!(listing_failure_line(&failure(true)), None);
        assert_eq!(
            listing_failure_line(&failure(false)).as_deref(),
            Some("[scan_remote_tree] warning: failed to list /root/: Path not found: /root")
        );
    }

    /// The other side of that refusal: a root that does not exist is the empty
    /// tree a sync into a new directory scans. It is still counted, so no orphan
    /// delete trusts the listing, and marked missing, so a run that reads from
    /// it is refused, but it is not a gap.
    #[tokio::test]
    async fn a_root_that_does_not_exist_is_an_empty_tree_not_a_gap() {
        for pool in [false, true] {
            let tree = WalkTreeProvider::new(std::collections::HashMap::new(), pool);
            let (rows, completeness, boundaries) = walk_tree(tree, None).await;
            assert!(rows.is_empty(), "(pool={pool})");
            assert_eq!(completeness.list_errors, 1, "(pool={pool})");
            assert!(boundaries.root_missing, "(pool={pool})");
            assert_eq!(boundaries.unbounded, None, "(pool={pool})");
            assert!(boundaries.unseen.is_empty(), "(pool={pool})");
            assert!(
                boundaries.first_failure.as_deref().is_some_and(|failure| {
                    failure.contains("failed to list /root")
                        && failure
                            .contains(&ProviderError::NotFound("/root".to_string()).to_string())
                }),
                "a refusal can say why (pool={pool}): {boundaries:?}"
            );
        }
    }

    /// The local walk's twin of an unlisted root: a root that cannot be read
    /// hides the whole tree and refuses the run.
    #[cfg(unix)]
    #[test]
    fn a_local_root_that_cannot_be_read_refuses_the_run() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
        let blocked = fs::read_dir(&root).is_err();
        let (entries, completeness, boundaries) =
            scan_local_tree_checked(root.to_str().unwrap(), &ScanOptions::default());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        if mode_did_not_block(blocked, &root) {
            return;
        }
        assert!(entries.is_empty());
        assert!(!completeness.is_complete());
        assert_eq!(boundaries.unbounded, Some("unreadable"));
    }

    /// A local root that does not exist is the empty tree a download into a new
    /// directory scans: counted and marked missing, not a gap.
    #[test]
    fn a_local_root_that_does_not_exist_is_an_empty_tree_not_a_gap() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("not-created-yet");
        let (entries, completeness, boundaries) =
            scan_local_tree_checked(root.to_str().unwrap(), &ScanOptions::default());
        assert!(entries.is_empty());
        assert_eq!(completeness.list_errors, 1);
        assert!(boundaries.root_missing);
        assert_eq!(boundaries.unbounded, None);
        assert!(boundaries.unseen.is_empty());
    }

    /// The flat recursive listing stops where the walk would, so a depth limit
    /// is no longer a reason to keep a scan off it: the listing applies the
    /// limit itself and names the directories it stops at.
    #[test]
    fn the_recursive_fast_path_applies_the_depth_limit_it_is_given() {
        let unlimited = ScanOptions::default();
        assert!(uses_recursive_fastpath(&unlimited, &None));
        let limited = ScanOptions {
            max_depth: Some(1),
            ..ScanOptions::default()
        };
        assert!(
            uses_recursive_fastpath(&limited, &None),
            "the listing applies the limit, so the walk is not needed a second time"
        );
    }

    /// A flat listing the provider cut short is not a whole tree, whatever the
    /// depth filter did with it afterwards. The cut is invisible in the entries
    /// that did arrive: S3 stops paginating at its own entry cap even with a
    /// continuation token in hand, and the filter can reduce everything that
    /// arrived to a single named boundary, so counting boundaries cannot see it
    /// either. What was never listed has no path to name, so the run is refused.
    #[test]
    fn a_truncated_flat_listing_refuses_the_run() {
        let row = RemoteEntry {
            rel_path: "a.txt".to_string(),
            size: 1,
            mtime: None,
            checksum_alg: None,
            checksum_hex: None,
        };
        let (_, completeness, boundaries) = fastpath_scan(
            vec![row],
            Vec::new(),
            Vec::new(),
            true,
            &ScanOptions::default(),
            &None,
        );
        assert!(
            !completeness.is_complete(),
            "a listing the provider cut short is not a complete tree"
        );
        assert_eq!(
            boundaries.unbounded,
            Some("entry_cap"),
            "what the provider never listed has no name to bound a run around"
        );
    }

    /// At depth zero the walk lists nothing at all, and the flat listing has no
    /// directory it may name in its place: the BFS leaves the whole tree unseen,
    /// so the decision is taken before the provider is asked.
    #[test]
    fn the_recursive_fast_path_is_not_used_at_depth_zero() {
        let stopped_at_the_root = ScanOptions {
            max_depth: Some(0),
            ..ScanOptions::default()
        };
        assert!(
            !uses_recursive_fastpath(&stopped_at_the_root, &None),
            "a limit that stops at the root leaves nothing for a flat listing to answer"
        );
    }

    /// Under a depth limit the flat listing must answer exactly as the walk
    /// does: the same entries, and the same directories named as unseen. They
    /// used to disagree, so a scan that took the fast path returned entries
    /// deeper than the limit while the other side of a run stopped at it, and
    /// every one of those entries read as missing on that side.
    #[tokio::test]
    async fn a_fast_path_listing_stops_where_the_walk_would() {
        use crate::providers::RemoteEntry as ProviderEntry;
        let root_listing = || {
            vec![
                provider_file("a.txt", "/root/a.txt", 1),
                ProviderEntry::directory("d1".to_string(), "/root/d1".to_string()),
            ]
        };
        let d1_listing = || {
            vec![
                provider_file("b.txt", "/root/d1/b.txt", 1),
                ProviderEntry::directory("d2".to_string(), "/root/d1/d2".to_string()),
            ]
        };
        let d2_listing = || vec![provider_file("c.txt", "/root/d1/d2/c.txt", 1)];
        let mut flat = root_listing();
        flat.extend(d1_listing());
        flat.extend(d2_listing());
        let tree = WalkTreeProvider::new(
            std::collections::HashMap::from([
                ("/root".to_string(), root_listing()),
                ("/root/d1".to_string(), d1_listing()),
                ("/root/d1/d2".to_string(), d2_listing()),
            ]),
            false,
        );
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            max_depth: Some(2),
            ..ScanOptions::default()
        };
        let (walked, _, walk_boundaries) = walk_tree_with(tree, opts.clone(), None).await;
        let (fast, _, fast_unseen) =
            adapt_fastpath_entries(flat, "/root", &opts).expect("the listing adapts");
        let mut walked_paths: Vec<&str> = walked.iter().map(|row| row.rel_path.as_str()).collect();
        let mut fast_paths: Vec<&str> = fast.iter().map(|row| row.rel_path.as_str()).collect();
        walked_paths.sort();
        fast_paths.sort();
        assert_eq!(
            walked_paths,
            vec!["a.txt", "d1/b.txt"],
            "what the walk keeps"
        );
        assert_eq!(
            fast_paths, walked_paths,
            "the listing keeps the same entries"
        );
        assert_eq!(
            walk_boundaries.unseen,
            vec![UnseenPath {
                rel_path: "d1/d2".to_string(),
                reason: "depth_limit",
                is_dir: Some(true),
            }],
            "what the walk stops at"
        );
        assert_eq!(
            fast_unseen, walk_boundaries.unseen,
            "the listing names the same directories"
        );
    }

    /// A cancel that lands while the flat recursive listing runs cannot cut the
    /// listing short, but the user asked the scan to stop: the result must not
    /// come back as a complete tree a sync would act on.
    #[test]
    fn a_fast_path_listing_cancelled_while_it_ran_refuses_the_run() {
        let row = || RemoteEntry {
            rel_path: "a.txt".to_string(),
            size: 1,
            mtime: None,
            checksum_alg: None,
            checksum_hex: None,
        };
        let raised = Some(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let (_, completeness, boundaries) = fastpath_scan(
            vec![row()],
            Vec::new(),
            Vec::new(),
            false,
            &ScanOptions::default(),
            &raised,
        );
        assert!(!completeness.is_complete());
        assert_eq!(boundaries.unbounded, Some("cancelled"));
        let (_, completeness, boundaries) = fastpath_scan(
            vec![row()],
            Vec::new(),
            Vec::new(),
            false,
            &ScanOptions::default(),
            &None,
        );
        assert!(completeness.is_complete());
        assert_eq!(boundaries, ScanBoundaries::default());
    }

    /// The paths a walk records as unseen count against its entry cap like its
    /// entries do: a tree with more directories at its depth limit, or more
    /// directories that fail to list, than the cap holds must not grow the list
    /// without bound. What no longer fits has no name, so the scan is truncated
    /// and unbounded, which refuses the run.
    #[tokio::test]
    async fn a_walk_records_its_unseen_paths_within_its_entry_cap() {
        use crate::providers::RemoteEntry;
        let wide_root = |listable: bool| {
            let subdirs: Vec<_> = (0..10)
                .map(|i| RemoteEntry::directory(format!("d{i}"), format!("/root/d{i}")))
                .collect();
            let mut dirs = std::collections::HashMap::from([("/root".to_string(), subdirs)]);
            if listable {
                for i in 0..10 {
                    dirs.insert(
                        format!("/root/d{i}"),
                        vec![RemoteEntry::file(
                            "f.txt".to_string(),
                            format!("/root/d{i}/f.txt"),
                            1,
                        )],
                    );
                }
            }
            dirs
        };
        for pool in [false, true] {
            for (case, listable, max_depth) in
                [("depth_limit", true, Some(1)), ("list_error", false, None)]
            {
                let tree = WalkTreeProvider::new(wide_root(listable), pool);
                let opts = ScanOptions {
                    disable_recursive_fastpath: true,
                    max_entries: Some(3),
                    max_depth,
                    ..ScanOptions::default()
                };
                let (_rows, completeness, boundaries) = walk_tree_with(tree, opts, None).await;
                assert!(
                    boundaries.unseen.len() + boundaries.links.len() <= 3,
                    "{case}: the unseen paths stay within the cap (pool={pool}), got {}",
                    boundaries.unseen.len()
                );
                assert!(!completeness.is_complete(), "{case} (pool={pool})");
                assert_eq!(
                    boundaries.unbounded,
                    Some("entry_cap"),
                    "{case} (pool={pool})"
                );
            }
        }
    }

    /// A listing keeps no more skipped links than the budget its walk gives it:
    /// a directory holding many links must not build the whole list before the
    /// walk applies its cap, and a listing that ran out of budget says so.
    #[tokio::test]
    async fn a_listing_keeps_its_skipped_links_within_its_budget() {
        use crate::providers::RemoteEntry;
        let links: Vec<_> = (0..5)
            .map(|i| {
                let mut link = RemoteEntry::directory(format!("link{i}"), format!("/root/link{i}"));
                link.is_symlink = true;
                link
            })
            .collect();
        let mut provider: Box<dyn StorageProvider> = Box::new(TreeProvider {
            dirs: std::collections::HashMap::from([("/root".to_string(), links)]),
        });
        let dir = RemoteScanDir {
            abs_dir: "/root".to_string(),
            rel_prefix: String::new(),
            depth: 0,
        };
        let Ok(batch) = scan_remote_dir(
            &mut provider,
            &dir,
            &ScanOptions::default(),
            &crate::sync_exclude::ExcludeMatcher::default(),
            false,
            &None,
            2,
        )
        .await
        else {
            panic!("the root lists");
        };
        assert_eq!(batch.skipped_links.len(), 2);
        assert!(batch.links_over_budget);
    }

    /// An in-memory tree that lists on independent clones and counts how many
    /// directory listings are in flight at once. Each sub-directory listing
    /// waits at a rendezvous until `parties` are open together, so a walk
    /// finishes only if the walker really lists that many directories at once.
    pub(crate) struct PoolTreeProvider {
        pub(crate) dirs: std::collections::HashMap<String, Vec<crate::providers::RemoteEntry>>,
        /// What the mock claims to be; the default is SFTP.
        pub(crate) provider_type: crate::providers::ProviderType,
        /// Streams the last `set_multi_thread_download` armed (0 = never called).
        pub(crate) armed_streams: Arc<std::sync::atomic::AtomicUsize>,
        pub(crate) ceiling: u16,
        pub(crate) in_flight: Arc<std::sync::atomic::AtomicUsize>,
        pub(crate) peak: Arc<std::sync::atomic::AtomicUsize>,
        pub(crate) rendezvous: Arc<tokio::sync::Barrier>,
    }

    impl PoolTreeProvider {
        /// A root with `width` sub-directories of one file each; the rendezvous
        /// opens when `width` sub-directory listings are in flight together.
        pub(crate) fn fan(width: usize, ceiling: u16) -> Self {
            use crate::providers::RemoteEntry;
            let mut dirs = std::collections::HashMap::new();
            dirs.insert(
                "/root".to_string(),
                (0..width)
                    .map(|i| RemoteEntry::directory(format!("d{i}"), format!("/root/d{i}")))
                    .collect(),
            );
            for i in 0..width {
                dirs.insert(
                    format!("/root/d{i}"),
                    vec![RemoteEntry::file(
                        "f.txt".to_string(),
                        format!("/root/d{i}/f.txt"),
                        1,
                    )],
                );
            }
            Self {
                dirs,
                provider_type: crate::providers::ProviderType::Sftp,
                armed_streams: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                ceiling,
                in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                peak: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                rendezvous: Arc::new(tokio::sync::Barrier::new(width)),
            }
        }
    }

    #[async_trait::async_trait]
    impl StorageProvider for PoolTreeProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> crate::providers::ProviderType {
            self.provider_type
        }
        fn display_name(&self) -> String {
            "pool-tree".to_string()
        }
        fn set_multi_thread_download(&mut self, streams: usize, _cutoff_bytes: u64) {
            self.armed_streams
                .store(streams, std::sync::atomic::Ordering::SeqCst);
        }
        fn list_executor_kind(&self) -> crate::providers::ProviderListExecutorKind {
            crate::providers::ProviderListExecutorKind::HttpClonePool
        }
        fn list_executor_max_sessions(&self) -> u16 {
            self.ceiling
        }
        fn clone_for_list(&self) -> Result<Box<dyn StorageProvider>, ProviderError> {
            Ok(Box::new(Self {
                dirs: self.dirs.clone(),
                provider_type: self.provider_type,
                armed_streams: Arc::clone(&self.armed_streams),
                ceiling: self.ceiling,
                in_flight: Arc::clone(&self.in_flight),
                peak: Arc::clone(&self.peak),
                rendezvous: Arc::clone(&self.rendezvous),
            }))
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
            path: &str,
        ) -> Result<Vec<crate::providers::RemoteEntry>, ProviderError> {
            use std::sync::atomic::Ordering;
            let entries = self
                .dirs
                .get(path)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(path.to_string()))?;
            if path != "/root" {
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                self.rendezvous.wait().await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(entries)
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
            Err(ProviderError::NotSupported("upload".to_string()))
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
            Err(ProviderError::NotFound(path.to_string()))
        }
        async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
            Ok(1)
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            Ok(self.dirs.contains_key(path))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("pool-tree".to_string())
        }
    }

    /// A listing entry named `..` (provider-controlled) must never become a
    /// row: with the serial walker gone, the guard has to live in the shared
    /// per-directory walk that both the locked and the pooled branch use.
    #[tokio::test]
    async fn a_traversing_remote_name_never_becomes_a_row() {
        use crate::providers::RemoteEntry;
        let mut dirs = std::collections::HashMap::new();
        dirs.insert(
            "/root".to_string(),
            vec![
                RemoteEntry::file("ok.txt".to_string(), "/root/ok.txt".to_string(), 1),
                RemoteEntry::file(
                    "../evil.txt".to_string(),
                    "/root/../evil.txt".to_string(),
                    1,
                ),
                RemoteEntry::directory("..".to_string(), "/".to_string()),
            ],
        );
        let mut provider: Box<dyn StorageProvider> = Box::new(TreeProvider { dirs });
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            ..ScanOptions::default()
        };
        let (rows, completeness, _) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            scan_remote_tree_checked(&mut provider, "/root", &opts),
        )
        .await
        .expect("a walk that follows `..` never finishes");
        let paths: Vec<_> = rows.iter().map(|r| r.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["ok.txt"], "the traversing entries are dropped");
        assert!(
            completeness.is_complete(),
            "a dropped hostile name is not a listing failure, as on main before"
        );
    }

    /// The walker every sync path calls lists `checkers` directories at once
    /// on a pool-backed provider, and hands the caller's provider back.
    #[tokio::test]
    async fn the_shared_walker_lists_checkers_directories_at_once_and_returns_the_provider() {
        let counting = PoolTreeProvider::fan(8, 8);
        let peak = Arc::clone(&counting.peak);
        let mut provider: Box<dyn StorageProvider> = Box::new(counting);
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            checkers: Some(8),
            ..ScanOptions::default()
        };
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            scan_remote_tree_checked(&mut provider, "/root", &opts),
        )
        .await;
        let delivered = peak.load(std::sync::atomic::Ordering::SeqCst);
        let (rows, completeness, _) = outcome.unwrap_or_else(|_| {
            panic!("the walk listed at most {delivered} directories at once, 8 requested")
        });
        assert_eq!(rows.len(), 8);
        assert!(completeness.is_complete());
        assert_eq!(delivered, 8);
        assert_eq!(
            provider.display_name(),
            "pool-tree",
            "the caller gets its own provider back, not the placeholder"
        );
    }

    /// Requested 203: a later connection loss still marks the scan when the
    /// first listing failure is a missing directory. The user-facing message
    /// stays the first one. Both the locked walk and the one-at-a-time clone
    /// pool record the transport flag.
    #[tokio::test]
    async fn pooled_session_action_later_listing_failure_still_marks_the_scan() {
        use crate::providers::RemoteEntry as Listed;
        let folder = |name: &str, path: &str| Listed::directory(name.to_string(), path.to_string());
        for pool in [false, true] {
            let mut tree = WalkTreeProvider::new(
                std::collections::HashMap::from([(
                    "/root".to_string(),
                    vec![
                        folder("denied", "/root/denied"),
                        folder("dead", "/root/dead"),
                    ],
                )]),
                pool,
            );
            tree.unlistable.insert("/root/denied".to_string());
            tree.transport_lost.insert("/root/dead".to_string());
            let (_rows, completeness, boundaries) = walk_tree_at(tree, "/root").await;
            assert_eq!(completeness.list_errors, 2, "pool={pool}");
            assert!(
                boundaries.transport_failure,
                "a later connection loss drops the pooled session (pool={pool})"
            );
            let first = boundaries.first_failure.expect("the first failure is kept");
            assert!(
                first.contains("Path not found"),
                "the first message stays the business error (pool={pool}): {first}"
            );
            assert!(
                !first.contains("Connection lost"),
                "the later transport error does not replace the first message (pool={pool}): {first}"
            );
        }
    }

    /// A missing directory whose path contains a transport phrase is still a
    /// business error. The typed `NotFound` keeps the session. Parsing the
    /// rendered sentence would match `broken pipe` and drop it.
    #[tokio::test]
    async fn pooled_session_action_a_not_found_whose_path_contains_a_needle_keeps_the_session() {
        for pool in [false, true] {
            let mut tree = WalkTreeProvider::new(std::collections::HashMap::new(), pool);
            tree.unlistable.insert("/remote/broken pipe".to_string());
            let (_rows, _completeness, boundaries) =
                walk_tree_at(tree, "/remote/broken pipe").await;
            assert!(
                !boundaries.transport_failure,
                "NotFound keeps the session even when the path contains a needle (pool={pool})"
            );
            let first = boundaries
                .first_failure
                .expect("the listing failure is kept");
            assert!(
                first.contains("broken pipe"),
                "the path is still in the message (pool={pool}): {first}"
            );
            assert!(
                first.contains("Path not found"),
                "the display stays NotFound (pool={pool}): {first}"
            );
        }
    }

    /// [`walk_tree_with`] from `root` instead of `/root`, bounded in time: a
    /// walk that loops must fail the test, not hang it.
    async fn walk_tree_at(
        tree: WalkTreeProvider,
        root: &str,
    ) -> (Vec<RemoteEntry>, ScanCompleteness, ScanBoundaries) {
        let pool = tree.pool;
        let holder: Arc<Mutex<Option<Box<dyn StorageProvider>>>> =
            Arc::new(Mutex::new(Some(Box::new(tree))));
        let model =
            crate::provider_transfer_executor::resolve_provider_list_session_model(&holder, 1)
                .await;
        assert_eq!(model.is_clone_pool(), pool);
        let opts = ScanOptions {
            disable_recursive_fastpath: true,
            ..ScanOptions::default()
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            scan_remote_tree_with_provider_lock_checked(holder, root, &opts, &model, None, None),
        )
        .await
        .unwrap_or_else(|_| panic!("the walk of {root} (pool={pool}) never finished"))
    }

    fn sorted_rows(rows: &[RemoteEntry]) -> Vec<&str> {
        let mut paths: Vec<&str> = rows.iter().map(|row| row.rel_path.as_str()).collect();
        paths.sort_unstable();
        paths
    }

    fn named_folder(rel_path: &str, reason: &'static str) -> UnseenPath {
        UnseenPath {
            rel_path: rel_path.to_string(),
            reason,
            is_dir: Some(true),
        }
    }

    /// A listing row the server gives `id` to, under the metadata key `key`.
    pub(crate) fn listed_with_id(
        path: &str,
        is_dir: bool,
        size: u64,
        (key, id): (&str, &str),
    ) -> crate::providers::RemoteEntry {
        use crate::providers::RemoteEntry as Listed;
        let name = path.rsplit('/').next().unwrap().to_string();
        let mut entry = if is_dir {
            Listed::directory(name, path.to_string())
        } else {
            Listed::file(name, path.to_string(), size)
        };
        entry.metadata.insert(key.to_string(), id.to_string());
        entry
    }

    /// Requested 160: Google Drive and MEGA keep several files, or folders, of
    /// one name in one folder. One row was kept for them, so a mirror could
    /// download, replace or delete another copy than the one compared, and
    /// what the second folder holds was never read. Such a name is no row, it
    /// is left alone on both sides with what is under it, and the scan stays
    /// complete, so everything else still syncs, deletes included.
    #[tokio::test]
    async fn a_name_the_server_holds_twice_is_left_alone_on_both_sides() {
        for key in ["id", "handle"] {
            for pool in [false, true] {
                let at = |path: &str, is_dir, size, id: &str| {
                    listed_with_id(path, is_dir, size, (key, id))
                };
                let dirs = std::collections::HashMap::from([
                    (
                        "/root".to_string(),
                        vec![
                            at("/root/twice.txt", false, 1, "f1"),
                            at("/root/one.txt", false, 1, "f3"),
                            at("/root/twice.txt", false, 2, "f2"),
                            at("/root/album", true, 0, "d1"),
                            at("/root/album", true, 0, "d2"),
                            at("/root/both", false, 1, "f4"),
                            at("/root/both", true, 0, "d3"),
                        ],
                    ),
                    (
                        "/root/album".to_string(),
                        vec![at("/root/album/photo.jpg", false, 1, "f5")],
                    ),
                    ("/root/both".to_string(), Vec::new()),
                ]);
                let (mut rows, health, boundaries) =
                    walk_tree_at(WalkTreeProvider::new(dirs, pool), "/root").await;
                assert_eq!(sorted_rows(&rows), ["one.txt"], "{key} pool={pool}");
                assert!(health.is_complete(), "{key} pool={pool}: {health:?}");
                assert_eq!(boundaries.unbounded, None, "{key} pool={pool}");
                let mut named: Vec<_> = boundaries
                    .unseen
                    .iter()
                    .map(|path| (path.rel_path.as_str(), path.reason, path.is_dir))
                    .collect();
                named.sort_unstable();
                assert_eq!(
                    named,
                    [
                        ("album", "duplicate_name", Some(true)),
                        ("both", "duplicate_name", None),
                        ("twice.txt", "duplicate_name", Some(false)),
                    ],
                    "{key} pool={pool}"
                );

                let local_row = |rel: &str| LocalEntry {
                    rel_path: rel.to_string(),
                    size: 1,
                    mtime: None,
                    sha256: None,
                };
                let mut locals: Vec<LocalEntry> =
                    ["twice.txt", "album/photo.jpg", "one.txt", "orphan.txt"]
                        .map(local_row)
                        .into();
                let tmp = tempdir().unwrap();
                let bound = ScanBound::apply(
                    tmp.path().to_str().unwrap(),
                    &mut locals,
                    &mut rows,
                    &ScanBoundaries::default(),
                    boundaries,
                );
                let kept: Vec<&str> = locals.iter().map(|row| row.rel_path.as_str()).collect();
                assert_eq!(
                    kept,
                    ["one.txt", "orphan.txt"],
                    "no local copy of a doubled name reads as an orphan"
                );
                assert_eq!(bound.refusal(), None);
                assert_eq!(
                    bound.left_out(&ScanBoundaries::default()),
                    [
                        ("album".to_string(), Some(true)),
                        ("both".to_string(), None),
                        ("twice.txt".to_string(), Some(false)),
                    ],
                    "the user is told"
                );
            }
        }
    }

    /// Only different ids make two objects. A server that gives none, or empty
    /// ones, and one that lists the same object twice, are read as before: one
    /// row, one walk of the folder, nothing left out.
    #[tokio::test]
    async fn a_name_listed_twice_without_two_ids_is_one_row_as_before() {
        for id in [None, Some(""), Some("same")] {
            for pool in [false, true] {
                let at = |path: &str, is_dir| {
                    let mut entry = listed_with_id(path, is_dir, 1, ("id", id.unwrap_or("")));
                    if id.is_none() {
                        entry.metadata.clear();
                    }
                    entry
                };
                let dirs = std::collections::HashMap::from([
                    (
                        "/root".to_string(),
                        vec![
                            at("/root/a.txt", false),
                            at("/root/a.txt", false),
                            at("/root/d", true),
                            at("/root/d", true),
                        ],
                    ),
                    ("/root/d".to_string(), vec![at("/root/d/f.txt", false)]),
                ]);
                let (rows, health, boundaries) =
                    walk_tree_at(WalkTreeProvider::new(dirs, pool), "/root").await;
                assert_eq!(sorted_rows(&rows), ["a.txt", "d/f.txt"], "{id:?} {pool}");
                assert!(health.is_complete(), "{id:?} {pool}");
                assert_eq!(boundaries, ScanBoundaries::default(), "{id:?} {pool}");
            }
        }
    }

    /// ImageKit's old listing gave every folder the path `/`. The walk followed
    /// it back to the account root from every folder, under a new relative
    /// prefix each time, and with two such folders a level it never finished.
    /// A folder that points at the root or above it is not walked; what it
    /// holds went unseen, so it is named and the scan is incomplete.
    #[tokio::test]
    async fn a_folder_spelled_as_the_account_root_is_not_walked_and_is_reported() {
        use crate::providers::RemoteEntry as Listed;
        let file = |name: &str, path: &str| Listed::file(name.to_string(), path.to_string(), 1);
        let folder = |name: &str, path: &str| Listed::directory(name.to_string(), path.to_string());
        for pool in [false, true] {
            let at_root = WalkTreeProvider::new(
                std::collections::HashMap::from([(
                    "/".to_string(),
                    vec![
                        file("a.txt", "/a.txt"),
                        folder("d1", "/"),
                        folder("d2", "/"),
                    ],
                )]),
                pool,
            );
            let below = WalkTreeProvider::new(
                std::collections::HashMap::from([
                    (
                        "/".to_string(),
                        vec![file("top.txt", "/top.txt"), folder("root", "/root")],
                    ),
                    (
                        "/root".to_string(),
                        vec![
                            file("a.txt", "/root/a.txt"),
                            folder("d1", "/"),
                            folder("d2", "/"),
                        ],
                    ),
                ]),
                pool,
            );
            for (tree, root) in [(at_root, "/"), (below, "/root")] {
                let (rows, completeness, boundaries) = walk_tree_at(tree, root).await;
                assert_eq!(sorted_rows(&rows), ["a.txt"], "{root} pool={pool}");
                assert_eq!(completeness.list_errors, 2, "{root} pool={pool}");
                assert!(!completeness.is_complete());
                let mut unseen = boundaries.unseen.clone();
                unseen.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
                assert_eq!(
                    unseen,
                    [
                        named_folder("d1", "loops_back"),
                        named_folder("d2", "loops_back")
                    ],
                    "{root} pool={pool}"
                );
                assert_eq!(boundaries.unbounded, None, "{root} pool={pool}");
            }
        }
    }

    /// Swift listed every folder inside itself: the listing of `/root/d1` held
    /// `d1` again, with the path `/root/d1`. The walk went down that same
    /// folder to its depth limit, returning its files once per level under a
    /// longer relative path. The folder is walked once, and the entry that
    /// named it inside itself is reported.
    #[tokio::test]
    async fn a_folder_listed_inside_itself_is_walked_once_and_reported() {
        use crate::providers::RemoteEntry as Listed;
        let file = |name: &str, path: &str| Listed::file(name.to_string(), path.to_string(), 1);
        let folder = |name: &str, path: &str| Listed::directory(name.to_string(), path.to_string());
        for pool in [false, true] {
            let tree = WalkTreeProvider::new(
                std::collections::HashMap::from([
                    (
                        "/root".to_string(),
                        vec![file("a.txt", "/root/a.txt"), folder("d1", "/root/d1")],
                    ),
                    (
                        "/root/d1".to_string(),
                        vec![folder("d1", "/root/d1"), file("b.txt", "/root/d1/b.txt")],
                    ),
                ]),
                pool,
            );
            let (rows, completeness, boundaries) = walk_tree_at(tree, "/root").await;
            assert_eq!(sorted_rows(&rows), ["a.txt", "d1/b.txt"], "pool={pool}");
            assert_eq!(completeness.list_errors, 1, "pool={pool}");
            assert!(!completeness.truncated, "no depth limit was reached");
            assert_eq!(
                boundaries.unseen,
                [named_folder("d1/d1", "loops_back")],
                "pool={pool}"
            );
        }
    }

    /// The five stray listings every walk in the app is held to
    /// ([`stray_listings`]), through the sync scan, serial and pooled: each
    /// file under the root once, and a complete scan. A folder named twice in
    /// one listing sits at one relative path, which the walk read, so a sync
    /// must not drop that folder from the comparison or hold back its
    /// deletes. The three shapes other walks refuse are spelled with a `..`
    /// segment, a name that is no place in the tree: the scan's traversal
    /// guard drops it before the walk decides, so nothing under the root goes
    /// unread. The refusals the scan does count, a folder named for a place
    /// it does not list, are pinned by the tests around this one.
    #[tokio::test]
    async fn the_scan_reads_each_stray_listing_like_every_other_walk() {
        for shape in stray_listings() {
            for pool in [false, true] {
                let tree = WalkTreeProvider::new(shape.dirs.clone(), pool);
                let (rows, completeness, boundaries) = walk_tree_at(tree, "/root").await;
                let case = format!("{} (pool={pool})", shape.case);
                assert_eq!(sorted_rows(&rows), shape.files, "{case}");
                assert_eq!(completeness.list_errors, 0, "{case}");
                assert_eq!(boundaries.unseen, [], "{case}");
            }
        }
    }

    /// A folder a listing names again under its own parent (a provider that
    /// lists one folder in two places) is walked once; the second place is a
    /// relative path the walk did not see, so it is named.
    #[tokio::test]
    async fn a_folder_named_twice_is_walked_once_and_the_second_place_is_reported() {
        use crate::providers::RemoteEntry as Listed;
        let file = |name: &str, path: &str| Listed::file(name.to_string(), path.to_string(), 1);
        let folder = |name: &str, path: &str| Listed::directory(name.to_string(), path.to_string());
        for pool in [false, true] {
            let tree = WalkTreeProvider::new(
                std::collections::HashMap::from([
                    (
                        "/root".to_string(),
                        vec![folder("a", "/root/a"), folder("b", "/root/b")],
                    ),
                    ("/root/a".to_string(), vec![folder("c", "/root/a/c")]),
                    ("/root/b".to_string(), vec![folder("c", "/root/a/c/")]),
                    (
                        "/root/a/c".to_string(),
                        vec![file("x.txt", "/root/a/c/x.txt")],
                    ),
                ]),
                pool,
            );
            let (rows, completeness, boundaries) = walk_tree_at(tree, "/root").await;
            assert_eq!(sorted_rows(&rows).len(), 1, "pool={pool}: {rows:?}");
            assert_eq!(completeness.list_errors, 1, "pool={pool}");
            assert_eq!(boundaries.unseen.len(), 1, "pool={pool}");
            assert_eq!(boundaries.unseen[0].reason, "already_listed", "pool={pool}");
        }
    }

    async fn inventory_test_walk(tree: WalkTreeProvider, opts: ScanOptions) -> RemoteScanInventory {
        let holder: Arc<Mutex<Option<Box<dyn StorageProvider>>>> =
            Arc::new(Mutex::new(Some(Box::new(tree))));
        let model =
            crate::provider_transfer_executor::resolve_provider_list_session_model(&holder, 2)
                .await;
        scan_remote_inventory_with_provider_lock_checked(holder, "/root", &opts, &model, None, None)
            .await
    }

    #[tokio::test]
    async fn compare_inventory_keeps_empty_folders_without_changing_file_scan() {
        use crate::providers::RemoteEntry as Listed;
        for pool in [false, true] {
            let tree = WalkTreeProvider::new(
                HashMap::from([
                    (
                        "/root".into(),
                        vec![
                            Listed::directory("empty".into(), "/root/empty".into()),
                            Listed::directory("album".into(), "/root/album".into()),
                        ],
                    ),
                    ("/root/empty".into(), vec![]),
                    (
                        "/root/album".into(),
                        vec![Listed::file("a".into(), "/root/album/a".into(), 18)],
                    ),
                ]),
                pool,
            );
            let (files, complete, _) =
                walk_tree(WalkTreeProvider::new(tree.dirs.clone(), pool), None).await;
            assert_eq!(sorted_rows(&files), ["album/a"]);
            assert!(complete.is_complete());
            let inventory = inventory_test_walk(tree, ScanOptions::default()).await;
            assert!(inventory.completeness.is_complete());
            assert_eq!(sorted_rows(&inventory.files), ["album/a"]);
            let mut dirs: Vec<_> = inventory
                .directories
                .iter()
                .map(|d| d.rel_path.as_str())
                .collect();
            dirs.sort_unstable();
            assert_eq!(dirs, ["album", "empty"]);
            assert_eq!(inventory.files.iter().map(|f| f.size).sum::<u64>(), 18);
        }
    }

    #[tokio::test]
    async fn compare_inventory_bounds_directory_only_trees() {
        use crate::providers::RemoteEntry as Listed;
        for pool in [false, true] {
            let tree = WalkTreeProvider::new(
                HashMap::from([(
                    "/root".into(),
                    (0..4)
                        .map(|i| Listed::directory(format!("d{i}"), format!("/root/d{i}")))
                        .collect(),
                )]),
                pool,
            );
            let inventory = inventory_test_walk(
                tree,
                ScanOptions {
                    max_entries: Some(2),
                    ..Default::default()
                },
            )
            .await;
            assert!(!inventory.completeness.is_complete());
            assert_eq!(inventory.boundaries.unbounded, Some("entry_cap"));
            assert!(inventory.directories.len() <= 2);
        }
    }

    #[tokio::test]
    async fn compare_inventory_keeps_unreadable_and_depth_boundaries() {
        use crate::providers::RemoteEntry as Listed;
        for pool in [false, true] {
            for depth_limit in [false, true] {
                let mut tree = WalkTreeProvider::new(
                    HashMap::from([
                        (
                            "/root".into(),
                            vec![Listed::directory("blocked".into(), "/root/blocked".into())],
                        ),
                        ("/root/blocked".into(), vec![]),
                    ]),
                    pool,
                );
                let mut opts = ScanOptions::default();
                if depth_limit {
                    opts.max_depth = Some(1);
                } else {
                    tree.unlistable.insert("/root/blocked".into());
                }
                let inventory = inventory_test_walk(tree, opts).await;
                assert!(!inventory.completeness.is_complete());
                assert_eq!(inventory.directories[0].rel_path, "blocked");
                assert_eq!(inventory.boundaries.unseen[0].rel_path, "blocked");
                assert_eq!(
                    inventory.boundaries.unseen[0].reason,
                    if depth_limit {
                        "depth_limit"
                    } else {
                        "list_error"
                    }
                );
            }
        }
    }

    #[test]
    fn compare_fast_inventory_preserves_implicit_parents_and_empty_markers() {
        use crate::providers::RemoteEntry as Listed;
        let entries = vec![
            Listed::file("a.txt".into(), "/root/album/deep/a.txt".into(), 18),
            Listed::file("b.txt".into(), "/root/album/deep/b.txt".into(), 18),
            Listed::directory("empty".into(), "/root/empty".into()),
            Listed::file("secret".into(), "/root/cache/secret".into(), 1),
        ];
        let opts = ScanOptions {
            exclude_patterns: vec!["*.txt".into(), "cache".into()],
            files_from: Some(HashSet::new()),
            ..Default::default()
        };
        let (dirs, cut) = fastpath_directory_rows(&entries, "/root", &opts).unwrap();
        assert!(!cut);
        assert_eq!(
            dirs.iter().map(|d| d.rel_path.as_str()).collect::<Vec<_>>(),
            ["album", "album/deep", "empty"]
        );
        assert!(adapt_fastpath_entries(entries, "/root", &opts)
            .unwrap()
            .0
            .is_empty());
    }

    #[test]
    fn compare_fast_inventory_caps_parents_and_rejects_outside_roots() {
        use crate::providers::RemoteEntry as Listed;
        let entries = vec![Listed::file("a".into(), "/root/a/b/c/file".into(), 1)];
        let (dirs, cut) = fastpath_directory_rows(
            &entries,
            "/root",
            &ScanOptions {
                max_entries: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cut);
        assert_eq!(dirs.len(), 2);
        assert!(fastpath_directory_rows(
            &[Listed::directory("other".into(), "/rootX/other".into())],
            "/root",
            &ScanOptions::default()
        )
        .is_none());
        assert!(fastpath_directory_rows(
            &[Listed::directory("root".into(), "/root".into())],
            "/root",
            &ScanOptions::default()
        )
        .unwrap()
        .0
        .is_empty());
    }

    #[tokio::test]
    async fn requested54_gui_scan_skips_self_markers_but_keeps_outside_errors() {
        use crate::providers::RemoteEntry as Listed;
        for pool in [false, true] {
            for outside in [false, true] {
                let mut entries = vec![
                    Listed::directory("root".into(), "/root".into()),
                    Listed::file("root".into(), "/root/".into(), 0),
                    Listed::file("a.txt".into(), "/root/a.txt".into(), 4),
                ];
                if outside {
                    entries.push(Listed::directory("away".into(), "/outside/away".into()));
                }
                let tree = WalkTreeProvider::new(
                    std::collections::HashMap::from([("/root".into(), entries)]),
                    pool,
                );
                let (rows, completeness, boundaries) = walk_tree_at(tree, "/root").await;
                assert_eq!(
                    sorted_rows(&rows),
                    ["a.txt"],
                    "pool={pool}, outside={outside}"
                );
                assert_eq!(completeness.list_errors, usize::from(outside));
                assert_eq!(completeness.is_complete(), !outside);
                assert_eq!(boundaries.unseen.len(), usize::from(outside));
            }
        }
    }

    /// The guard must not refuse a root the provider spells differently from
    /// the caller: SFTP resolves `www` against its working directory and lists
    /// absolute children, and a case-insensitive provider answers in its own
    /// case. Every folder is walked and the scan is complete.
    #[tokio::test]
    async fn a_root_the_provider_spells_differently_is_walked_whole() {
        use crate::providers::RemoteEntry as Listed;
        let file = |name: &str, path: &str| Listed::file(name.to_string(), path.to_string(), 1);
        let folder = |name: &str, path: &str| Listed::directory(name.to_string(), path.to_string());
        for pool in [false, true] {
            for (root, base) in [("www", "/home/u/www"), ("/photos", "/Photos")] {
                let tree = WalkTreeProvider::new(
                    std::collections::HashMap::from([
                        (
                            root.to_string(),
                            vec![
                                file("a.txt", &format!("{base}/a.txt")),
                                folder("css", &format!("{base}/css")),
                            ],
                        ),
                        (
                            format!("{base}/css"),
                            vec![file("s.css", &format!("{base}/css/s.css"))],
                        ),
                    ]),
                    pool,
                );
                let (rows, completeness, boundaries) = walk_tree_at(tree, root).await;
                assert_eq!(
                    sorted_rows(&rows),
                    ["a.txt", "css/s.css"],
                    "{root} pool={pool}"
                );
                assert!(completeness.is_complete(), "{root} pool={pool}");
                assert_eq!(boundaries, ScanBoundaries::default(), "{root} pool={pool}");
            }
        }
    }
}
