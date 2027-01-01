//! AeroCloud file versioning: automatic backup of overwritten/deleted files.
//!
//! When a sync operation would overwrite or delete a local file, the previous
//! version is archived in `.aeroversions/` with a timestamp suffix.
//! Three strategies inspired by Syncthing:
//! - **TrashCan**: keep all, auto-cleanup after N days
//! - **Simple**: keep last N copies per file
//! - **Staggered**: decreasing frequency (1/hour for 24h, 1/day for 30d, 1/week older)

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::cloud_service::download_stage::{publish, Destination};
use crate::providers::atomic_write::is_download_staging_name;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tracing::info;

/// The folder in `.aeroversions` for the copies of a file whose name leaves no
/// room for the time of the copy: `.long/<folder>/<name>/<time>`.
const LONG_NAMES: &str = ".long";

/// The longest name of a file, in bytes, on the disks AeroFTP runs on.
const LONGEST_NAME: usize = 255;

/// The start of the folder a copy is made in, next to where it goes. Scans and
/// watchers skip it ([`is_download_staging_name`]).
const STAGE_PREFIX: &str = ".aeroftp-version-";

/// How long the folder of a copy is left alone by the cleanup: after that,
/// whoever made it was stopped.
const STAGE_KEPT_FOR: std::time::Duration = std::time::Duration::from_secs(86400);

/// The length of the time `text` begins with, as [`SyncVersioning::archive`]
/// writes it: `YYYYMMDD-HHMMSS`, then `-<number>` for another copy of the same
/// second.
fn stamp_len(text: &str) -> Option<usize> {
    const STAMP: usize = 15;
    let bytes = text.as_bytes();
    let stamped = bytes.len() >= STAMP
        && bytes[..STAMP].iter().enumerate().all(|(i, b)| match i {
            8 => *b == b'-',
            _ => b.is_ascii_digit(),
        });
    if !stamped {
        return None;
    }
    let number = text[STAMP..].strip_prefix('-').map_or(0, |rest| {
        rest.bytes().take_while(u8::is_ascii_digit).count()
    });
    Some(if number == 0 {
        STAMP
    } else {
        STAMP + 1 + number
    })
}

/// The name of the file `archive_name` is a copy of, and when it was made, from
/// `<stem>~<time><extension>`. A file name can hold a `~` of its own, even
/// followed by a time, so the one that counts is the first with a time and
/// nothing but an extension after it.
fn parse_archive_name(archive_name: &str) -> Option<(String, &str)> {
    archive_name.match_indices('~').find_map(|(tilde, _)| {
        let after = &archive_name[tilde + 1..];
        let (stamp, extension) = after.split_at(stamp_len(after)?);
        let only_an_extension =
            extension.is_empty() || extension.starts_with('.') && !extension[1..].contains('.');
        only_an_extension.then(|| (format!("{}{extension}", &archive_name[..tilde]), stamp))
    })
}

/// A relative path as the sync writes it, with `/` on every platform.
fn slashed(path: &Path) -> String {
    let parts: Vec<_> = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

/// Put what `path` holds on the disk: the file it is a copy of is about to go.
fn flush(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let opened = std::fs::File::options().write(true).open(path);
    #[cfg(not(windows))]
    let opened = std::fs::File::open(path);
    match opened.and_then(|file| file.sync_all()) {
        // The copy of a read-only file on Windows, and a disk that cannot be
        // asked. Neither says the copy is not whole.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported | ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        done => done,
    }
}

/// Copy `from` whole, in a folder of its own in `folder`, which goes with what
/// is left in it. A copy that fails, or is stopped, never has a name a finished
/// one has.
fn copy_aside(from: &Path, folder: &Path) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let stage = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(folder)?;
    let copy = stage.path().join("copy");
    std::fs::copy(from, &copy)?;
    flush(&copy)?;
    Ok((stage, copy))
}

/// Versioning strategy for archived files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VersioningStrategy {
    /// No versioning: overwritten files are lost
    Disabled,
    /// Keep all versions, auto-delete after max_age_days
    TrashCan {
        #[serde(default = "default_max_age")]
        max_age_days: u32,
    },
    /// Keep last N versions per file
    Simple {
        #[serde(default = "default_max_copies")]
        max_copies: u32,
    },
    /// Decreasing frequency: 1/hour 24h, 1/day 30d, 1/week older
    Staggered,
}

fn default_max_age() -> u32 {
    30
}
fn default_max_copies() -> u32 {
    5
}

impl Default for VersioningStrategy {
    fn default() -> Self {
        Self::TrashCan { max_age_days: 30 }
    }
}

/// A single archived version of a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionEntry {
    /// Path to the archived file
    pub archive_path: PathBuf,
    /// Original relative path (from sync root)
    pub original_relative: String,
    /// Timestamp when archived
    pub archived_at: String,
    /// File size in bytes
    pub size: u64,
}

/// Statistics from a cleanup operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupStats {
    pub deleted_count: u32,
    pub freed_bytes: u64,
}

/// File versioning engine for AeroCloud sync.
pub struct SyncVersioning {
    strategy: VersioningStrategy,
    versions_dir: PathBuf,
    sync_root: PathBuf,
}

impl SyncVersioning {
    /// Create a new versioning engine for the given sync root.
    pub fn new(sync_root: &Path, strategy: VersioningStrategy) -> Self {
        let versions_dir = sync_root.join(".aeroversions");
        Self {
            strategy,
            versions_dir,
            sync_root: sync_root.to_path_buf(),
        }
    }

    /// Check if versioning is enabled.
    pub fn is_enabled(&self) -> bool {
        self.strategy != VersioningStrategy::Disabled
    }

    /// Archive a file before it gets overwritten or deleted.
    /// Returns the path where the archived copy was stored.
    pub fn archive(&self, file_path: &Path) -> Result<PathBuf, String> {
        if !self.is_enabled() {
            return Err("Versioning is disabled".to_string());
        }

        if !file_path.exists() {
            return Err(format!("File does not exist: {}", file_path.display()));
        }

        // Compute relative path from sync root
        let relative = file_path
            .strip_prefix(&self.sync_root)
            .map_err(|_| "File is not inside sync root".to_string())?;

        // .aeroversions/<relative_dir>/<stem>~<timestamp>.<ext>
        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
        let stem = relative
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = relative
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let (usual, by_name) = self.folders_of(relative);
        let stamped = format!("{stem}~{ts}");
        let saved = if stamped.len() + ext.len() > LONGEST_NAME {
            Self::save_copy(file_path, &by_name, &ts, "")
        } else {
            match Self::save_copy(file_path, &usual, &stamped, &ext) {
                // Some disks take shorter names only.
                Err(e) if e.kind() == ErrorKind::InvalidFilename => {
                    Self::save_copy(file_path, &by_name, &ts, "")
                }
                saved => saved,
            }
        };
        let archive_path = saved.map_err(|e| format!("Failed to archive file: {}", e))?;

        info!(
            "[Versioning] Archived {} -> {}",
            relative.display(),
            archive_path.display()
        );

        Ok(archive_path)
    }

    /// The folders that can hold the copies of the file `relative`: the usual
    /// one, and the one for a long name.
    fn folders_of(&self, relative: &Path) -> (PathBuf, PathBuf) {
        let parent = relative.parent().unwrap_or(Path::new(""));
        (
            self.versions_dir.join(parent),
            self.versions_dir.join(LONG_NAMES).join(relative),
        )
    }

    /// Copy `file` to `<folder>/<name><ext>`, or to `<name>-<number><ext>` where
    /// that is taken. The copy gets the name when it is whole, never before.
    fn save_copy(file: &Path, folder: &Path, name: &str, ext: &str) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(folder)?;
        let mut staged = None;
        for number in 0..=u16::MAX {
            let path = folder.join(match number {
                0 => format!("{name}{ext}"),
                _ => format!("{name}-{number}{ext}"),
            });
            match std::fs::symlink_metadata(&path) {
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                // Also a name too long for this disk, before the copy is made.
                Err(e) => return Err(e),
            }
            let (_stage, copy) = match &staged {
                Some(staged) => staged,
                None => staged.insert(copy_aside(file, folder)?),
            };
            if publish(copy, &path, &Destination::Absent)? {
                return Ok(path);
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    }

    /// The file `archive_path` is a copy of, relative to the sync root, and when
    /// the copy was made. `None` for a file [`Self::archive`] did not put there.
    fn read_archive_path(&self, archive_path: &Path) -> Option<(String, String)> {
        let relative = archive_path.strip_prefix(&self.versions_dir).ok()?;
        let name = relative.file_name()?.to_string_lossy();
        let folder = relative.parent()?;
        if let Ok(original) = folder.strip_prefix(LONG_NAMES) {
            if stamp_len(&name) == Some(name.len()) && original.file_name().is_some() {
                return Some((slashed(original), name.into_owned()));
            }
        }
        let (original, stamp) = parse_archive_name(&name)?;
        Some((slashed(&folder.join(original)), stamp.to_string()))
    }

    /// List all archived versions of a specific file.
    pub fn list_versions(&self, relative_path: &str) -> Result<Vec<VersionEntry>, String> {
        let relative = Path::new(relative_path);
        let wanted = slashed(relative);
        let (usual, by_name) = self.folders_of(relative);
        let mut versions = Vec::new();
        for folder in [usual, by_name] {
            let entries = match std::fs::read_dir(&folder) {
                Ok(entries) => entries,
                // No copy there, or a disk that takes no name as long as this.
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidFilename) => {
                    continue
                }
                Err(e) => return Err(format!("Failed to read versions dir: {}", e)),
            };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                match self.read_archive_path(&entry.path()) {
                    Some((original, stamp)) if meta.is_file() && original == wanted => {
                        versions.push(VersionEntry {
                            archive_path: entry.path(),
                            original_relative: relative_path.to_string(),
                            archived_at: stamp,
                            size: meta.len(),
                        });
                    }
                    _ => {}
                }
            }
        }

        versions.sort_by(|a, b| b.archived_at.cmp(&a.archived_at));
        Ok(versions)
    }

    /// List ALL archived versions across all files (for browse-all UI mode).
    pub fn list_all_versions(&self) -> Result<Vec<VersionEntry>, String> {
        let mut all = Vec::new();
        if !self.versions_dir.exists() {
            return Ok(all);
        }
        self.walk_versions(|path, meta| {
            if meta.is_file() {
                let (original_relative, archived_at) =
                    self.read_archive_path(path).unwrap_or_else(|| {
                        let here = path.strip_prefix(&self.versions_dir).unwrap_or(path);
                        (slashed(here), String::new())
                    });
                all.push(VersionEntry {
                    archive_path: path.to_path_buf(),
                    original_relative,
                    archived_at,
                    size: meta.len(),
                });
            }
        })?;
        all.sort_by(|a, b| b.archived_at.cmp(&a.archived_at));
        Ok(all)
    }

    /// Restore an archived version to its original location.
    ///
    /// The file there now is archived first, and stays as it is if it cannot
    /// be, if the version cannot be copied whole, or if it is saved meanwhile.
    pub fn restore(&self, version: &VersionEntry) -> Result<(), String> {
        let target = self.sync_root.join(&version.original_relative);
        let failed = |e: std::io::Error| format!("Failed to restore file: {}", e);

        let parent = target.parent().unwrap_or(&self.sync_root);
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create target dir: {}", e))?;
        let before = Destination::read(&target).map_err(failed)?;
        let (_stage, copy) = copy_aside(&version.archive_path, parent).map_err(failed)?;

        let kept = match &before {
            Destination::Held(_) if self.is_enabled() => Some(
                self.archive(&target)
                    .map_err(|e| format!("The current file was kept: {e}"))?,
            ),
            _ => None,
        };
        let placed = publish(&copy, &target, &before);
        if !matches!(placed, Ok(true)) {
            // The same file is still there: its copy would only pile up.
            if let Some(kept) = kept.filter(|_| before.is_still_at(&target)) {
                let _ = std::fs::remove_file(kept);
            }
        }
        if !placed.map_err(failed)? {
            return Err("The file changed during the restore and was kept".to_string());
        }

        info!(
            "[Versioning] Restored {} from {}",
            version.original_relative,
            version.archive_path.display()
        );

        Ok(())
    }

    /// Run cleanup based on the configured strategy.
    pub fn cleanup(&self) -> Result<CleanupStats, String> {
        if !self.versions_dir.exists() {
            return Ok(CleanupStats {
                deleted_count: 0,
                freed_bytes: 0,
            });
        }

        match &self.strategy {
            VersioningStrategy::Disabled => Ok(CleanupStats {
                deleted_count: 0,
                freed_bytes: 0,
            }),
            VersioningStrategy::TrashCan { max_age_days } => self.cleanup_by_age(*max_age_days),
            VersioningStrategy::Simple { max_copies } => self.cleanup_by_count(*max_copies),
            VersioningStrategy::Staggered => self.cleanup_staggered(),
        }
    }

    /// The key that puts the copies of one file together, and no others.
    /// CLAUDE-AV-B3-07.
    fn retention_group(&self, path: &Path) -> Option<String> {
        self.read_archive_path(path).map(|(original, _)| original)
    }

    /// Delete versions older than max_age_days.
    fn cleanup_by_age(&self, max_age_days: u32) -> Result<CleanupStats, String> {
        let cutoff = std::time::SystemTime::now()
            - std::time::Duration::from_secs(u64::from(max_age_days) * 86400);
        let mut stats = CleanupStats {
            deleted_count: 0,
            freed_bytes: 0,
        };

        self.walk_versions(|path, meta| {
            if let Ok(modified) = meta.modified() {
                if modified < cutoff {
                    stats.freed_bytes += meta.len();
                    if std::fs::remove_file(path).is_ok() {
                        stats.deleted_count += 1;
                    }
                }
            }
        })?;

        self.cleanup_empty_dirs()?;
        Ok(stats)
    }

    /// Keep only the newest max_copies versions per original file.
    fn cleanup_by_count(&self, max_copies: u32) -> Result<CleanupStats, String> {
        let mut stats = CleanupStats {
            deleted_count: 0,
            freed_bytes: 0,
        };

        // Group by original file
        let mut groups: std::collections::HashMap<String, Vec<(PathBuf, u64)>> =
            std::collections::HashMap::new();

        self.walk_versions(|path, meta| {
            if let Some(key) = self.retention_group(path) {
                groups
                    .entry(key)
                    .or_default()
                    .push((path.to_path_buf(), meta.len()));
            }
        })?;

        for (_key, mut versions) in groups {
            // Sort by filename (timestamp is in the name): newest first
            versions.sort_by(|a, b| b.0.cmp(&a.0));
            for (path, size) in versions.into_iter().skip(max_copies as usize) {
                if std::fs::remove_file(&path).is_ok() {
                    stats.deleted_count += 1;
                    stats.freed_bytes += size;
                }
            }
        }

        self.cleanup_empty_dirs()?;
        Ok(stats)
    }

    /// Staggered cleanup: 1/hour for 24h, 1/day for 30d, 1/week for older.
    fn cleanup_staggered(&self) -> Result<CleanupStats, String> {
        let now = std::time::SystemTime::now();
        let mut stats = CleanupStats {
            deleted_count: 0,
            freed_bytes: 0,
        };

        let mut groups: std::collections::HashMap<
            String,
            Vec<(PathBuf, std::time::SystemTime, u64)>,
        > = std::collections::HashMap::new();

        self.walk_versions(|path, meta| {
            if let (Some(key), Ok(modified)) = (self.retention_group(path), meta.modified()) {
                groups
                    .entry(key)
                    .or_default()
                    .push((path.to_path_buf(), modified, meta.len()));
            }
        })?;

        for (_key, mut versions) in groups {
            versions.sort_by_key(|b| std::cmp::Reverse(b.1)); // Newest first

            let mut kept_in_hour: std::collections::HashMap<u64, bool> =
                std::collections::HashMap::new();
            let mut kept_in_day: std::collections::HashMap<u64, bool> =
                std::collections::HashMap::new();
            let mut kept_in_week: std::collections::HashMap<u64, bool> =
                std::collections::HashMap::new();

            for (path, modified, size) in &versions {
                let age_secs = now
                    .duration_since(*modified)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let keep = if age_secs < 86400 {
                    // < 24h: keep 1 per hour
                    let hour_bucket = age_secs / 3600;
                    kept_in_hour.insert(hour_bucket, true).is_none()
                } else if age_secs < 86400 * 30 {
                    // < 30d: keep 1 per day
                    let day_bucket = age_secs / 86400;
                    kept_in_day.insert(day_bucket, true).is_none()
                } else {
                    // > 30d: keep 1 per week
                    let week_bucket = age_secs / (86400 * 7);
                    kept_in_week.insert(week_bucket, true).is_none()
                };

                if !keep && std::fs::remove_file(path).is_ok() {
                    stats.deleted_count += 1;
                    stats.freed_bytes += size;
                }
            }
        }

        self.cleanup_empty_dirs()?;
        Ok(stats)
    }

    /// Walk all files in .aeroversions/ recursively.
    fn walk_versions(
        &self,
        mut callback: impl FnMut(&Path, std::fs::Metadata),
    ) -> Result<(), String> {
        fn walk(dir: &Path, cb: &mut dyn FnMut(&Path, std::fs::Metadata)) -> Result<(), String> {
            if !dir.exists() {
                return Ok(());
            }
            let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
            for entry in entries.flatten() {
                let path = entry.path();
                // CLAUDE-AV-B3-06: stat with symlink_metadata (does NOT follow
                // the link) and skip symlinks outright. `path.metadata()` follows
                // symlinks, so a directory symlink planted inside .aeroversions/
                // would make cleanup recurse into (and remove_file from) a tree
                // OUTSIDE the versions store. Version archives are always plain
                // files written by `archive()`, so skipping symlinks loses nothing.
                let meta = match path.symlink_metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    // A copy being made, or one that was stopped.
                    if !is_download_staging_name(&entry.file_name()) {
                        walk(&path, cb)?;
                    }
                } else {
                    cb(&path, meta);
                }
            }
            Ok(())
        }
        walk(&self.versions_dir, &mut callback)
    }

    /// Remove empty directories inside .aeroversions/, and what a copy that was
    /// stopped left.
    fn cleanup_empty_dirs(&self) -> Result<(), String> {
        fn remove_empty(dir: &Path) -> Result<bool, String> {
            if !dir.exists() {
                return Ok(true);
            }
            let entries: Vec<_> = std::fs::read_dir(dir).map_err(|e| e.to_string())?.collect();
            let mut all_empty = true;
            for entry in entries.into_iter().flatten() {
                let path = entry.path();
                if is_download_staging_name(&entry.file_name()) {
                    let stopped = entry
                        .metadata()
                        .and_then(|meta| meta.modified())
                        .is_ok_and(|made| made.elapsed().is_ok_and(|age| age > STAGE_KEPT_FOR));
                    if !stopped || std::fs::remove_dir_all(&path).is_err() {
                        all_empty = false;
                    }
                } else if path.is_dir() {
                    if !remove_empty(&path)? {
                        all_empty = false;
                    }
                } else {
                    all_empty = false;
                }
            }
            if all_empty {
                let _ = std::fs::remove_dir(dir);
            }
            Ok(all_empty)
        }
        remove_empty(&self.versions_dir)?;
        Ok(())
    }

    /// Calculate total disk usage of .aeroversions/.
    pub fn disk_usage(&self) -> u64 {
        let mut total = 0u64;
        self.walk_versions(|_, meta| {
            total += meta.len();
        })
        .ok();
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn archive_and_list_versions_round_trip() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let file_path = root.join("docs/report.txt");
        write_file(&file_path, "v1");

        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
        let archived = versioning.archive(&file_path).unwrap();
        assert!(archived.exists());

        let versions = versioning.list_versions("docs/report.txt").unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].original_relative, "docs/report.txt");
        assert_eq!(versions[0].size, 2);
        assert!(versioning.disk_usage() >= 2);
    }

    #[test]
    fn restore_archives_current_file_without_overwriting_previous_archive() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let file_path = root.join("docs/report.txt");
        write_file(&file_path, "remote-version");

        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
        let archived = versioning.archive(&file_path).unwrap();

        write_file(&file_path, "local-version");
        let entry = VersionEntry {
            archive_path: archived,
            original_relative: "docs/report.txt".to_string(),
            archived_at: String::new(),
            size: 0,
        };
        versioning.restore(&entry).unwrap();

        let restored = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(restored, "remote-version");

        let versions = versioning.list_versions("docs/report.txt").unwrap();
        assert_eq!(versions.len(), 2);
    }

    /// CLAUDE-AV-B3-07: count-based retention must not pool two originals that
    /// share a stem (`report.txt`, `report.log`) into one budget. Pre-fix the
    /// stem-only key merged all 8 archives; keeping the newest 3 wiped both
    /// `.log` versions.
    #[test]
    fn retention_by_count_keys_on_full_filename_not_stem() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versions_dir = root.join(".aeroversions");
        std::fs::create_dir_all(&versions_dir).unwrap();
        // 6 versions of report.txt, 2 of report.log, distinct timestamps.
        for i in 1..=6 {
            write_file(
                &versions_dir.join(format!("report~20260716-10000{}.txt", i)),
                "t",
            );
        }
        for i in 1..=2 {
            write_file(
                &versions_dir.join(format!("report~20260716-10000{}.log", i)),
                "l",
            );
        }

        let versioning = SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 3 });
        versioning.cleanup_by_count(3).unwrap();

        // report.txt keeps exactly 3; report.log's independent budget keeps its 2.
        assert_eq!(versioning.list_versions("report.txt").unwrap().len(), 3);
        assert_eq!(versioning.list_versions("report.log").unwrap().len(), 2);
    }

    /// CLAUDE-AV-B3-06: `walk_versions` must not follow a symlink planted inside
    /// .aeroversions/, or age/count cleanup would recurse into and delete files
    /// OUTSIDE the versions store.
    #[cfg(unix)]
    #[test]
    fn walk_versions_does_not_follow_symlinks() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versions_dir = root.join(".aeroversions");
        std::fs::create_dir_all(&versions_dir).unwrap();
        write_file(&versions_dir.join("keep~20260716-100001.txt"), "v");

        // A directory OUTSIDE the versions store, holding a file that must survive.
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim.txt");
        write_file(&victim, "precious");

        // Plant a directory symlink inside .aeroversions/ pointing at it.
        std::os::unix::fs::symlink(&outside, versions_dir.join("evil-link")).unwrap();

        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 1 });
        let mut visited: Vec<PathBuf> = Vec::new();
        versioning
            .walk_versions(|p, _| visited.push(p.to_path_buf()))
            .unwrap();

        assert!(
            !visited.iter().any(|p| p.ends_with("victim.txt")),
            "walk followed the symlink into an outside directory: {:?}",
            visited
        );
        assert!(victim.exists());
    }

    /// Names whose copies were read back as another file, or not made at all.
    /// The copy adds 16 bytes to the name, and a name holds 255.
    fn awkward_names() -> Vec<String> {
        let mut names: Vec<String> = [
            "a.txt",
            "a~b.txt",
            "a~c.txt",
            "note.txt~",
            "~lock",
            "README",
            ".env",
            "x.a~b",
            "a~20260101-120000.txt",
            "x.a~20260101-120000",
            "docs/a~b.txt",
        ]
        .map(String::from)
        .into();
        names.push(format!("{}.txt", "l".repeat(251)));
        names.push(format!("docs/{}.txt", "l".repeat(251)));
        names.push(format!("docs/{}", "m".repeat(255)));
        names
    }

    /// Every file comes back under its own name and over no other, whatever
    /// its name holds, from the list of one file and from the list of all.
    #[test]
    fn every_name_is_listed_and_restored_as_itself() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
        let names = awkward_names();
        let mut wrong = Vec::new();
        for name in &names {
            write_file(&root.join(name), &format!("old {name}"));
            if let Err(e) = versioning.archive(&root.join(name)) {
                wrong.push(format!("{name}: not archived: {e}"));
            }
            write_file(&root.join(name), &format!("new {name}"));
        }
        let all = versioning.list_all_versions().unwrap();
        for name in &names {
            let here = versioning.list_versions(name).unwrap();
            let listed: Vec<_> = here.iter().map(|v| &v.archive_path).collect();
            let in_all: Vec<_> = all
                .iter()
                .filter(|v| v.original_relative.replace('\\', "/") == *name)
                .map(|v| &v.archive_path)
                .collect();
            let held = here.iter().all(|v| {
                std::fs::read_to_string(&v.archive_path).unwrap() == format!("old {name}")
            });
            if listed.len() != 1 || in_all != listed || !held {
                wrong.push(format!("{name}: listed {listed:?}, among all {in_all:?}"));
            }
            if here.iter().any(|v| !is_stamp(&v.archived_at)) {
                wrong.push(format!("{name}: {:?}", here[0].archived_at));
            }
        }
        for version in &all {
            versioning.restore(version).unwrap();
        }
        for name in &names {
            let now = std::fs::read_to_string(root.join(name)).unwrap();
            if now != format!("old {name}") {
                wrong.push(format!("{name}: holds {now:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The cleanup by count gives each file its own copies to keep.
    #[test]
    fn the_cleanup_by_count_tells_the_names_apart() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versioning = SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 1 });
        let names = awkward_names();
        for name in &names {
            write_file(&root.join(name), name);
            let _ = versioning.archive(&root.join(name));
            let _ = versioning.archive(&root.join(name));
        }
        versioning.cleanup().unwrap();
        let wrong: Vec<_> = names
            .iter()
            .filter_map(|name| {
                let left = versioning
                    .list_all_versions()
                    .unwrap()
                    .iter()
                    .filter(|v| std::fs::read_to_string(&v.archive_path).unwrap() == *name)
                    .count();
                (left != 1).then(|| format!("{name}: {left} copies left"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A restore that cannot keep the file it would replace leaves it alone.
    #[test]
    fn a_restore_that_cannot_keep_the_current_file_leaves_it() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        write_file(&root.join("docs/a.txt"), "current");
        let version = root.join(".aeroversions/a~20260101-120000.txt");
        write_file(&version, "old");
        // A file where the folder of its copies goes.
        write_file(&root.join(".aeroversions/docs"), "in the way");
        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
        let done = versioning.restore(&VersionEntry {
            archive_path: version,
            original_relative: "docs/a.txt".into(),
            archived_at: String::new(),
            size: 3,
        });
        let now = std::fs::read_to_string(root.join("docs/a.txt")).unwrap();
        assert_eq!((done.is_err(), now.as_str()), (true, "current"));
    }

    /// A copy that is being made is no version, and the one a sudden stop left
    /// goes with a cleanup a day later.
    #[test]
    fn a_copy_that_was_not_finished_is_no_version() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versioning = SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 5 });
        let stage = root.join(".aeroversions/docs/.aeroftp-version-Ab12");
        write_file(&stage.join("copy"), "only its begin");
        assert!(versioning.list_all_versions().unwrap().is_empty());
        assert_eq!(versioning.disk_usage(), 0);
        versioning.cleanup().unwrap();
        assert!(stage.exists(), "it may be in use");
        let two_days_ago = std::time::SystemTime::now() - 2 * STAGE_KEPT_FOR;
        filetime::set_file_mtime(&stage, two_days_ago.into()).unwrap();
        versioning.cleanup().unwrap();
        assert!(!root.join(".aeroversions").exists());
    }

    fn is_stamp(text: &str) -> bool {
        let digits = |part: &str, n| part.len() == n && part.bytes().all(|b| b.is_ascii_digit());
        let mut parts = text.splitn(3, '-');
        parts.next().is_some_and(|p| digits(p, 8)) && parts.next().is_some_and(|p| digits(p, 6))
    }
}
