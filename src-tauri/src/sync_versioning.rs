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
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tracing::info;

/// The folder in `.aeroversions` for the copies of a file whose name leaves no
/// room for the time of the copy: `.long/<folder>/<name>/<time>`.
const LONG_NAMES: &str = ".long";

/// The longest name of a file, in bytes, on the disks AeroFTP runs on.
const LONGEST_NAME: usize = 255;

/// The start of the folder a copy is made in, next to where it goes. Scans and
/// watchers skip it ([`crate::providers::atomic_write::is_download_staging_name`]).
/// A UUID follows: it tells the folder from one of the user's ([`is_stage`]).
const STAGE_PREFIX: &str = ".aeroftp-version-";

/// The one file in that folder. No finished copy is called so: the name of each
/// has a time in it.
const UNFINISHED: &str = "copy";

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

/// When a copy was made, and its number among those of the same second.
type Made = (DateTime<Utc>, u32);

/// [`Made`] from the time in the name of a copy, not from the date of the file: on
/// some platforms that is the one of the original. `None` for a time that does
/// not exist.
fn made_at(stamp: &str) -> Option<Made> {
    let (time, number) = stamp.split_at_checked(15)?;
    let time = NaiveDateTime::parse_from_str(time, "%Y%m%d-%H%M%S").ok()?;
    let number = match number.strip_prefix('-') {
        Some(number) => number.parse().ok()?,
        None => 0,
    };
    Some((time.and_utc(), number))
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

/// Whether the disk was not asked to keep what it was given, because it cannot
/// be: the copy of a read-only file on Windows, a folder that cannot be opened,
/// a network disk. None of these says that something was not kept.
fn cannot_be_asked(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    let unsupported = matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::ENOTSUP | libc::ENOTTY | libc::EISDIR)
    );
    #[cfg(not(unix))]
    let unsupported = false;
    unsupported
        || matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::Unsupported | ErrorKind::InvalidInput
        )
}

/// Put what `path` holds on the disk: the file it is a copy of is about to go.
fn flush(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let opened = std::fs::File::options().write(true).open(path);
    #[cfg(not(windows))]
    let opened = std::fs::File::open(path);
    match opened.and_then(|file| file.sync_all()) {
        Err(e) if cannot_be_asked(&e) => Ok(()),
        done => done,
    }
}

#[cfg(all(test, unix))]
thread_local! {
    /// The folder whose names cannot be put on the disk, and the error.
    static REFUSED_FOLDER: std::cell::RefCell<Option<(PathBuf, i32)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(unix)]
fn sync_folder(folder: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(code) = REFUSED_FOLDER.with_borrow(|refused| {
        let (refused, code) = refused.as_ref()?;
        (refused == folder).then_some(*code)
    }) {
        return Err(std::io::Error::from_raw_os_error(code));
    }
    std::fs::File::open(folder)?.sync_all()
}

/// Put the names in `folder` on the disk. The versions can be on another disk
/// than the file, and a crash could then lose the name of the copy and not the
/// removal of the file.
fn flush_names(folder: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    sync_folder(folder).or_else(|e| if cannot_be_asked(&e) { Ok(()) } else { Err(e) })?;
    #[cfg(not(unix))]
    let _ = folder;
    Ok(())
}

/// Create `folder` and what is missing above it, with their names on the disk.
fn create_folder(folder: &Path) -> std::io::Result<()> {
    let missing: Vec<_> = folder.ancestors().take_while(|at| !at.exists()).collect();
    std::fs::create_dir_all(folder)?;
    let mut parents = missing.iter().filter_map(|made| made.parent());
    let flushed = parents.try_for_each(flush_names);
    if flushed.is_err() {
        // The next copy would find them, and not ask for their names again.
        for made in &missing {
            let _ = std::fs::remove_dir(made);
        }
    }
    flushed
}

/// Copy `from` whole, in a folder of its own in `folder`, which goes with what
/// is left in it. A copy that fails, or is stopped, never has a name a finished
/// one has.
fn copy_aside(from: &Path, folder: &Path) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let stage = tempfile::Builder::new()
        .prefix(&format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4()))
        .rand_bytes(0)
        .tempdir_in(folder)?;
    let copy = stage.path().join(UNFINISHED);
    std::fs::copy(from, &copy)?;
    flush(&copy)?;
    Ok((stage, copy))
}

/// Whether `folder` is one a copy is made in ([`copy_aside`]): it has a name
/// only that gives, and holds the unfinished copy, or nothing yet. Next to the
/// files of the user, a folder that only begins the same way is theirs.
fn is_stage(folder: &Path) -> bool {
    let named = folder.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        let Some(id) = name.strip_prefix(STAGE_PREFIX) else {
            return false;
        };
        // As it is written there: a UUID can be read in other forms too.
        uuid::Uuid::try_parse(id)
            .is_ok_and(|read| read.get_version_num() == 4 && read.to_string() == id)
    });
    named
        && std::fs::read_dir(folder).is_ok_and(|mut entries| {
            entries.all(|entry| {
                entry.is_ok_and(|entry| {
                    entry.file_name() == UNFINISHED
                        && entry.file_type().is_ok_and(|kind| kind.is_file())
                })
            })
        })
}

/// Remove the folder of a copy that was stopped ([`is_stage`]), once it is too
/// old to be in use. `false` if it is still there.
fn remove_stopped(stage: &Path) -> bool {
    let stopped = std::fs::symlink_metadata(stage)
        .and_then(|meta| meta.modified())
        .is_ok_and(|made| made.elapsed().is_ok_and(|age| age > STAGE_KEPT_FOR));
    if stopped {
        let _ = std::fs::remove_file(stage.join(UNFINISHED));
    }
    stopped && std::fs::remove_dir(stage).is_ok()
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CleanupStats {
    pub deleted_count: u32,
    pub freed_bytes: u64,
    /// Versions that could not be deleted, and why the first one could not.
    pub failed_count: u32,
    pub error: Option<String>,
    /// It was told to go no further, so there may be more to delete.
    #[serde(skip)]
    pub stopped: bool,
    /// How many copies it had still to delete when it was told so.
    #[serde(skip)]
    pub left: u32,
}

/// A copy in `.aeroversions`, as a cleanup sees it.
pub(crate) struct SavedCopy {
    made: Made,
    path: PathBuf,
    pub(crate) size: u64,
    modified: Option<SystemTime>,
}

impl SavedCopy {
    pub(crate) fn made_at(&self) -> DateTime<Utc> {
        self.made.0
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// When its contents were last written, in nanoseconds since 1970, negative
    /// before it. `None` where the disk does not say.
    pub(crate) fn modified(&self) -> Option<i128> {
        let nanos = |since: std::time::Duration| since.as_nanos() as i128;
        let time = self.modified?.duration_since(SystemTime::UNIX_EPOCH);
        Some(time.map_or_else(|before| -nanos(before.duration()), nanos))
    }
}

#[cfg(test)]
thread_local! {
    /// Run once by [`SyncVersioning::delete`], right before it deletes a copy.
    pub(crate) static BEFORE_REMOVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// The stretch of time of which [`VersioningStrategy::Staggered`] keeps the
/// newest copy: an hour in the last day, a day in the last 30, a week before.
/// They are those of the calendar, and a week begins on Monday. Counted back from
/// `now` they would move with it, and each cleanup would take one more of the
/// copies the last one kept.
fn staggered_slot(now: DateTime<Utc>, made: DateTime<Utc>) -> (i64, i64) {
    const HOUR: i64 = 3600;
    const DAY: i64 = 24 * HOUR;
    // Time is counted from a Thursday, three days into its week.
    let (length, into) = match (now - made).num_seconds() {
        age if age < DAY => (HOUR, 0),
        age if age < 30 * DAY => (DAY, 0),
        _ => (7 * DAY, 3 * DAY),
    };
    (length, (made.timestamp() + into).div_euclid(length))
}

/// File versioning engine for AeroCloud sync.
pub struct SyncVersioning {
    strategy: VersioningStrategy,
    versions_dir: PathBuf,
    sync_root: PathBuf,
    /// Run by a restore once the file it replaces is archived.
    #[cfg(test)]
    after_archive: Option<Box<dyn Fn() + Send + Sync>>,
}

impl SyncVersioning {
    /// Create a new versioning engine for the given sync root.
    pub fn new(sync_root: &Path, strategy: VersioningStrategy) -> Self {
        let versions_dir = sync_root.join(".aeroversions");
        Self {
            strategy,
            versions_dir,
            sync_root: sync_root.to_path_buf(),
            #[cfg(test)]
            after_archive: None,
        }
    }

    /// Check if versioning is enabled.
    pub fn is_enabled(&self) -> bool {
        self.strategy != VersioningStrategy::Disabled
    }

    /// Archive a file before it gets overwritten or deleted.
    /// Returns the path where the archived copy was stored.
    pub fn archive(&self, file_path: &Path) -> Result<PathBuf, String> {
        let now = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
        self.archive_at(file_path, &now)
    }

    /// [`Self::archive`], with `ts` for the time in the name.
    fn archive_at(&self, file_path: &Path, ts: &str) -> Result<PathBuf, String> {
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
        let mut number = 0;
        // So that only folders, never copies, go right below `.long`.
        let in_long = relative.starts_with(LONG_NAMES);
        let saved = if in_long || stamped.len() + ext.len() > LONGEST_NAME {
            Self::save_copy(file_path, &by_name, ts, "", &mut number)
        } else {
            match Self::save_copy(file_path, &usual, &stamped, &ext, &mut number) {
                // Some disks take shorter names only. The number goes on from
                // there: it says which copy of the second is the newest.
                Err(e) if e.kind() == ErrorKind::InvalidFilename => {
                    Self::save_copy(file_path, &by_name, ts, "", &mut number)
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
    /// that is taken, from `number` on, which is left at the last one tried. The
    /// copy gets the name when it is whole, never before, and loses it if the
    /// disk does not keep the name.
    fn save_copy(
        file: &Path,
        folder: &Path,
        name: &str,
        ext: &str,
        number: &mut u16,
    ) -> std::io::Result<PathBuf> {
        create_folder(folder)?;
        let mut staged = None;
        for next in *number..=u16::MAX {
            *number = next;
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
                return match flush_names(folder) {
                    Ok(()) => Ok(path),
                    Err(e) => {
                        // The file stays: its copy would only pile up.
                        let _ = std::fs::remove_file(&path);
                        Err(e)
                    }
                };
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
                // No copy there: no folder, the copy of another file in its
                // place, or a disk that takes no name as long as this.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidFilename
                    ) =>
                {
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

        versions.sort_by_key(|v| std::cmp::Reverse(made_at(&v.archived_at)));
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
        all.sort_by_key(|v| std::cmp::Reverse(made_at(&v.archived_at)));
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
        #[cfg(test)]
        if let Some(hook) = &self.after_archive {
            hook();
        }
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
    #[cfg(test)]
    fn cleanup(&self) -> Result<CleanupStats, String> {
        self.cleanup_at(Utc::now())
    }

    #[cfg(test)]
    fn cleanup_at(&self, now: DateTime<Utc>) -> Result<CleanupStats, String> {
        if !self.is_enabled() {
            return Ok(CleanupStats::default());
        }
        self.delete(self.expired(now)?.0, || Ok(Some(())))
    }

    /// The copies that the strategy no longer keeps as of `now`, and whether
    /// there is any copy at all. Copies made later do not count, so that asking
    /// again for the same time gives the same ones. A file whose name is not the
    /// one of a copy is none.
    ///
    /// One of the second of `now`, or of the one before, always stays: another can
    /// still come in that second, and would take the number this one frees. It
    /// would then sort before an older copy. The next cleanup deletes it.
    pub(crate) fn expired(&self, now: DateTime<Utc>) -> Result<(Vec<SavedCopy>, bool), String> {
        // By the file they are copies of, each with its own to keep.
        // CLAUDE-AV-B3-07.
        let mut files: HashMap<String, Vec<SavedCopy>> = HashMap::new();
        self.walk_versions(|path, meta| {
            let copy = self.read_archive_path(path);
            if let Some((original, made)) = copy.and_then(|(o, stamp)| Some((o, made_at(&stamp)?)))
            {
                files.entry(original).or_default().push(SavedCopy {
                    made,
                    path: path.to_path_buf(),
                    size: meta.len(),
                    modified: meta.modified().ok(),
                });
            }
        })?;

        let any = !files.is_empty();
        let mut expired = Vec::new();
        for mut copies in files.into_values() {
            copies.retain(|copy| copy.made.0 <= now);
            copies.sort_by_key(|copy| std::cmp::Reverse(copy.made));
            let mut kept = HashSet::new();
            for (newer, copy) in copies.into_iter().enumerate() {
                let (made, _) = copy.made;
                let keep = match &self.strategy {
                    VersioningStrategy::Disabled => true,
                    VersioningStrategy::TrashCan { max_age_days } => {
                        now - made <= TimeDelta::days(i64::from(*max_age_days))
                    }
                    VersioningStrategy::Simple { max_copies } => newer < *max_copies as usize,
                    VersioningStrategy::Staggered => kept.insert(staggered_slot(now, made)),
                };
                let second_over = made.timestamp().abs_diff(now.timestamp()) > 1;
                if !keep && second_over {
                    expired.push(copy);
                }
            }
        }
        Ok((expired, any))
    }

    /// Delete `copies`, what a stopped copy left and the folders that are left
    /// empty. Asked before each copy, `go_on` ends it there with `None`. What it
    /// gives is held until that copy is deleted. Where it cannot say, the copies
    /// that are left count as not deleted.
    pub(crate) fn delete<Held>(
        &self,
        copies: Vec<SavedCopy>,
        go_on: impl Fn() -> Result<Option<Held>, String>,
    ) -> Result<CleanupStats, String> {
        let mut stats = CleanupStats::default();
        if !self.is_enabled() {
            return Ok(stats);
        }
        let mut left = copies.len() as u32;
        stats.stopped = go_on()?.is_none();
        if stats.stopped {
            stats.left = left;
            return Ok(stats);
        }
        self.remove_stopped_restores();
        for copy in copies {
            let _held = match go_on() {
                Ok(Some(held)) => held,
                Ok(None) => {
                    stats.stopped = true;
                    stats.left = left;
                    return Ok(stats);
                }
                Err(e) => {
                    stats.failed_count += left;
                    stats.error.get_or_insert(e);
                    return Ok(stats);
                }
            };
            left -= 1;
            #[cfg(test)]
            if let Some(run) = BEFORE_REMOVE.take() {
                run();
            }
            match std::fs::remove_file(&copy.path) {
                Ok(()) => {
                    stats.deleted_count += 1;
                    stats.freed_bytes += copy.size;
                }
                // Gone meanwhile.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    stats.failed_count += 1;
                    stats.error.get_or_insert_with(|| e.to_string());
                }
            }
        }
        // What was deleted is said even if an empty folder stays.
        if let Err(e) = self.cleanup_empty_dirs() {
            tracing::warn!("[Versioning] The empty folders were not all removed: {e}");
        }
        Ok(stats)
    }

    /// Remove what a killed restore left: its copy is made next to the file, so
    /// in a folder with a file that has versions.
    fn remove_stopped_restores(&self) {
        let mut folders = HashSet::new();
        let _ = self.walk_versions(|path, _| {
            if let Some((original, _)) = self.read_archive_path(path) {
                let file = self.sync_root.join(original);
                folders.extend(file.parent().map(Path::to_path_buf));
            }
        });
        for folder in folders {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                // Not what a link points to.
                let folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
                if folder && is_stage(&entry.path()) {
                    remove_stopped(&entry.path());
                }
            }
        }
    }

    /// Walk all files in .aeroversions/ recursively.
    fn walk_versions(
        &self,
        mut callback: impl FnMut(&Path, std::fs::Metadata),
    ) -> Result<(), String> {
        fn walk(dir: &Path, cb: &mut dyn FnMut(&Path, std::fs::Metadata)) -> Result<(), String> {
            let entries = match std::fs::read_dir(dir) {
                // Gone meanwhile.
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                entries => entries.map_err(|e| e.to_string())?,
            };
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                let path = entry.path();
                // CLAUDE-AV-B3-06: stat with symlink_metadata (does NOT follow
                // the link) and skip symlinks outright. `path.metadata()` follows
                // symlinks, so a directory symlink planted inside .aeroversions/
                // would make cleanup recurse into (and remove_file from) a tree
                // OUTSIDE the versions store. Version archives are always plain
                // files written by `archive()`, so skipping symlinks loses nothing.
                let meta = match path.symlink_metadata() {
                    Ok(m) => m,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.to_string()),
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    // A copy being made, or one that was stopped.
                    if !is_stage(&path) {
                        walk(&path, cb)?;
                    }
                } else {
                    cb(&path, meta);
                }
            }
            Ok(())
        }
        // No versions yet, which is not the same as a disk that is not there.
        match std::fs::symlink_metadata(&self.versions_dir) {
            Err(e) if e.kind() == ErrorKind::NotFound && self.sync_root.is_dir() => return Ok(()),
            there => there.map_err(|e| e.to_string())?,
        };
        std::fs::metadata(&self.versions_dir).map_err(|e| e.to_string())?;
        walk(&self.versions_dir, &mut callback)
    }

    /// Remove empty directories inside .aeroversions/, and what a copy that was
    /// stopped left. What is behind a link is not in there, and is left alone.
    fn cleanup_empty_dirs(&self) -> Result<(), String> {
        fn remove_empty(dir: &Path) -> Result<bool, String> {
            if !dir.exists() {
                return Ok(true);
            }
            let entries: Vec<_> = std::fs::read_dir(dir).map_err(|e| e.to_string())?.collect();
            let mut all_empty = true;
            for entry in entries.into_iter().flatten() {
                let path = entry.path();
                // Not of what a link points to.
                let folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
                if folder && is_stage(&path) {
                    if !remove_stopped(&path) {
                        all_empty = false;
                    }
                } else if folder {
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

    /// The name of a folder a copy is made in.
    fn stage_name() -> String {
        format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4())
    }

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
        versioning.cleanup().unwrap();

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
        // Once their second is over.
        let later = Utc::now() + chrono::Duration::hours(1);
        versioning.cleanup_at(later).unwrap();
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
        let stage = root.join(".aeroversions/docs").join(stage_name());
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

    /// A restore that cannot copy the version, or that finds the file changed
    /// when it is about to replace it, leaves that file as it is. Neither leaves
    /// an unfinished copy in the folder of the file.
    #[test]
    fn a_restore_that_stops_leaves_the_file_and_no_unfinished_copy() {
        let mut wrong = Vec::new();
        for unreadable in [true, false] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            let here = root.join("docs/a.txt");
            write_file(&here, "current");
            let version = root.join(".aeroversions/docs/a~20260101-120000.txt");
            if unreadable {
                // A folder cannot be copied as a file.
                std::fs::create_dir_all(&version).unwrap();
            } else {
                write_file(&version, "old");
            }
            let mut versioning =
                SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
            let file = here.clone();
            versioning.after_archive = Some(Box::new(move || {
                std::fs::write(&file, "saved during the restore").unwrap();
            }));
            let done = versioning.restore(&VersionEntry {
                archive_path: version.clone(),
                original_relative: "docs/a.txt".into(),
                archived_at: String::new(),
                size: 3,
            });
            let now = std::fs::read_to_string(&here).unwrap();
            // What the file held before the change is a whole version.
            let (expected, added): (_, &[&str]) = if unreadable {
                ("current", &[])
            } else {
                ("saved during the restore", &["current"])
            };
            let saved: Vec<_> = versioning
                .list_all_versions()
                .unwrap()
                .into_iter()
                .filter(|v| v.archive_path != version)
                .map(|v| std::fs::read_to_string(v.archive_path).unwrap())
                .collect();
            let beside = std::fs::read_dir(root.join("docs")).unwrap().count();
            if done.is_ok() || now != expected || saved != added || beside != 1 {
                wrong.push(format!(
                    "unreadable: {unreadable}: {done:?}, holds {now:?}, versions {saved:?}, {beside} in the folder"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The cleanup stays in `.aeroversions`: what is behind a link there is not
    /// its own, whatever its name.
    #[cfg(unix)]
    #[test]
    fn the_cleanup_does_not_follow_a_link_out_of_the_versions() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("sync");
        let outside = tmp.path().join("outside");
        let old = std::time::SystemTime::now() - 2 * STAGE_KEPT_FOR;
        write_file(&root.join(".aeroversions/a~20260101-120000.txt"), "a");
        std::fs::create_dir_all(outside.join("empty")).unwrap();
        let stage = stage_name();
        let below = format!("stage/{stage}");
        for stage in [&below, &stage] {
            write_file(&outside.join(stage).join(UNFINISHED), "precious");
            filetime::set_file_mtime(outside.join(stage), old.into()).unwrap();
        }
        let link = |to: &str, name: &str| {
            std::os::unix::fs::symlink(outside.join(to), root.join(".aeroversions").join(name))
                .unwrap();
        };
        link("", "link");
        link(&stage, &stage_name());
        SyncVersioning::new(&root, VersioningStrategy::Simple { max_copies: 5 })
            .cleanup()
            .unwrap();
        let gone: Vec<_> = [
            "empty".to_string(),
            format!("{below}/{UNFINISHED}"),
            format!("{stage}/{UNFINISHED}"),
        ]
        .into_iter()
        .filter(|path| !outside.join(path).exists())
        .collect();
        assert!(gone.is_empty(), "deleted outside: {gone:?}");
    }

    /// A file, or a folder, can have a name that begins as the one of a folder
    /// a copy is made in. Its versions are listed, counted and kept all the
    /// same, and an unfinished copy next to them is still none.
    #[test]
    fn versions_of_a_name_like_a_stage_are_versions() {
        let long = format!("{STAGE_PREFIX}{}", "n".repeat(244 - STAGE_PREFIX.len()));
        let stage = stage_name();
        let mut wrong = Vec::new();
        for name in [
            long.clone(),
            format!("docs/{long}"),
            format!("{stage}/a.txt"),
            format!("{stage}/{UNFINISHED}"),
            format!("{stage}/{}", "m".repeat(250)),
            format!(".aeroftp-proton-dl-{}", "n".repeat(225)),
        ] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            write_file(&root.join(&name), "saved");
            let versioning =
                SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 5 });
            let saved = versioning.archive(&root.join(&name)).unwrap();
            let folder = saved.parent().unwrap();
            let unfinished = folder.join(stage_name());
            write_file(&unfinished.join(UNFINISHED), "only its begin");
            let old = std::time::SystemTime::now() - 2 * STAGE_KEPT_FOR;
            for path in folder.ancestors().take_while(|path| *path != root) {
                filetime::set_file_mtime(path, old.into()).unwrap();
            }
            filetime::set_file_mtime(&unfinished, old.into()).unwrap();
            let all = versioning.list_all_versions().unwrap();
            let listed: Vec<_> = all.iter().map(|v| v.original_relative.as_str()).collect();
            let used = versioning.disk_usage();
            versioning.cleanup().unwrap();
            let left = (saved.exists(), unfinished.exists());
            if listed != [name.as_str()] || used != 5 || left != (true, false) {
                wrong.push(format!(
                    "{name}: listed {listed:?}, {used} bytes, version and unfinished copy left: {left:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The newest copy is the one kept, wherever each is: in the folder for
    /// long names where the number of a second copy makes the name too long, and
    /// past the tenth copy of one second.
    #[test]
    fn the_cleanup_by_count_keeps_the_newest_copy() {
        let mut wrong = Vec::new();
        for (length, copies) in [(239, 2), (239, 3), (230, 2), (238, 12), (20, 12)] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            let file = root.join("n".repeat(length));
            let versioning =
                SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 1 });
            for copy in 0..copies {
                write_file(&file, &format!("copy {copy}"));
                versioning.archive_at(&file, "20260101-120000").unwrap();
            }
            let newest = versioning.list_versions(&"n".repeat(length)).unwrap();
            let first = std::fs::read_to_string(&newest[0].archive_path).unwrap();
            versioning.cleanup().unwrap();
            let left: Vec<_> = versioning
                .list_all_versions()
                .unwrap()
                .iter()
                .map(|v| std::fs::read_to_string(&v.archive_path).unwrap())
                .collect();
            let last = format!("copy {}", copies - 1);
            if first != last || left != [last] {
                wrong.push(format!(
                    "{length} letters, {copies} copies: listed first {first:?}, kept {left:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A restore that is killed leaves its copy next to the file, out of the
    /// versions and under a name the sync skips: the cleanup finds it there.
    #[test]
    fn a_cleanup_removes_what_a_killed_restore_left() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
        for name in ["docs/a.txt", "b.txt"] {
            write_file(&root.join(name), name);
            versioning.archive(&root.join(name)).unwrap();
        }
        let long_ago = std::time::SystemTime::now() - 2 * STAGE_KEPT_FOR;
        let left = |folder: &str, file: &str, old: bool| {
            let folder = root.join(folder);
            write_file(&folder.join(file), "half");
            if old {
                filetime::set_file_mtime(&folder, long_ago.into()).unwrap();
            }
            folder
        };
        let killed = [
            left(&format!("docs/{}", stage_name()), UNFINISHED, true),
            left(&stage_name(), UNFINISHED, true),
        ];
        let kept = [
            left(&format!("docs/{}", stage_name()), UNFINISHED, false),
            left(&format!("docs/{}", stage_name()), "mine.txt", true),
            left("docs/plain", UNFINISHED, true),
        ];
        versioning.cleanup().unwrap();
        for folder in &killed {
            assert!(!folder.exists(), "{} was left", folder.display());
        }
        for folder in &kept {
            assert!(folder.exists(), "{} was removed", folder.display());
        }
        assert!(root.join("docs/a.txt").exists() && root.join("b.txt").exists());
        assert_eq!(versioning.list_versions("docs/a.txt").unwrap().len(), 1);
    }

    /// Next to the files of the user, a folder that only looks like the one of
    /// a copy is theirs. The one [`copy_aside`] made is told by its name.
    #[test]
    fn a_folder_of_the_user_named_like_a_stage_is_kept() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versioning = SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 5 });
        let file = root.join("docs/a.txt");
        write_file(&file, "a");
        versioning.archive(&file).unwrap();
        let id = uuid::Uuid::new_v4();
        let theirs: Vec<_> = [
            "backup".to_string(),
            "Ab12cd".to_string(),
            String::new(),
            format!("{id}-old"),
            id.simple().to_string(),
            id.to_string().to_uppercase(),
            uuid::Uuid::nil().to_string(),
        ]
        .into_iter()
        .map(|end| root.join("docs").join(format!("{STAGE_PREFIX}{end}")))
        .collect();
        for folder in &theirs {
            write_file(&folder.join(UNFINISHED), "precious");
        }
        let (stage, _) = copy_aside(&file, &root.join("docs")).unwrap();
        let ours = stage.keep();
        let old = std::time::SystemTime::now() - 2 * STAGE_KEPT_FOR;
        for folder in theirs.iter().chain([&ours]) {
            filetime::set_file_mtime(folder, old.into()).unwrap();
        }
        versioning.cleanup().unwrap();
        let gone: Vec<_> = theirs
            .iter()
            .filter(|folder| !folder.join(UNFINISHED).exists())
            .collect();
        assert!(gone.is_empty(), "deleted: {gone:?}");
        assert!(!ours.exists(), "{} was left", ours.display());
    }

    /// The file is about to be replaced: a version whose name, or whose folder's
    /// name, cannot be put on the disk is no version, this time and the next.
    /// It leaves nothing behind, and a restore keeps the current file.
    #[cfg(unix)]
    #[test]
    fn a_version_whose_name_is_not_on_the_disk_is_no_version() {
        let mut wrong = Vec::new();
        // The folder of the copy, and the two that hold a new folder.
        for refused in [".aeroversions/docs", ".aeroversions", ""] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            let file = root.join("docs/a.txt");
            write_file(&file, "current");
            write_file(&root.join("old.txt"), "old");
            let versioning =
                SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 5 });
            let old = VersionEntry {
                archive_path: root.join("old.txt"),
                original_relative: "docs/a.txt".into(),
                archived_at: String::new(),
                size: 3,
            };
            // As the folder is joined, without a `/` at the end.
            let folder = match refused {
                "" => root.to_path_buf(),
                _ => root.join(refused),
            };
            REFUSED_FOLDER.set(Some((folder, libc::EIO)));
            let archived = [versioning.archive(&file), versioning.archive(&file)];
            let restored = versioning.restore(&old);
            REFUSED_FOLDER.set(None);
            let left = versioning.list_all_versions().unwrap().len();
            let holds = std::fs::read_to_string(&file).unwrap();
            let again = versioning.restore(&old);
            if archived.iter().any(Result::is_ok) || restored.is_ok() || left != 0 {
                wrong.push(format!(
                    "{refused:?}: {archived:?}, restore {restored:?}, {left} versions"
                ));
            }
            if holds != "current" || again.is_err() {
                wrong.push(format!("{refused:?}: holds {holds:?}, then {again:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Some disks cannot be asked to put the names of a folder on the disk:
    /// versions are made there all the same.
    #[cfg(unix)]
    #[test]
    fn a_disk_that_cannot_flush_a_folder_still_keeps_versions() {
        let codes = [
            libc::EINVAL,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EBADF,
            libc::ENOTTY,
            libc::EACCES,
        ];
        for code in codes {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            write_file(&root.join("a.txt"), "a");
            let versioning =
                SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 5 });
            for folder in [root.to_path_buf(), root.join(".aeroversions")] {
                REFUSED_FOLDER.set(Some((folder, code)));
                let archived = versioning.archive(&root.join("a.txt"));
                REFUSED_FOLDER.set(None);
                assert!(archived.is_ok(), "error {code}: {archived:?}");
            }
        }
    }

    /// A cleanup between two copies of the same second frees no number for the
    /// next one, which would then sort before an older copy and be the one the
    /// following cleanup deletes.
    #[test]
    fn a_cleanup_within_the_second_keeps_the_next_copy_the_newest() {
        let second = "20260101-120000";
        let now = made_at(second).unwrap().0;
        let by_count = VersioningStrategy::Simple { max_copies: 1 };
        for (length, strategy) in [
            (20, by_count.clone()),
            (239, by_count.clone()),
            (255, by_count),
            (20, VersioningStrategy::Staggered),
        ] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            let name = "n".repeat(length);
            let versioning = SyncVersioning::new(root, strategy.clone());
            let archive = |text: &str| {
                write_file(&root.join(&name), text);
                versioning.archive_at(&root.join(&name), second).unwrap();
            };
            archive("first");
            archive("second");
            versioning.cleanup_at(now).unwrap();
            archive("third");
            // The same second is long gone.
            let later = now + chrono::Duration::hours(1);
            versioning.cleanup_at(later).unwrap();
            let left: Vec<_> = versioning
                .list_versions(&name)
                .unwrap()
                .iter()
                .map(|v| std::fs::read_to_string(&v.archive_path).unwrap())
                .collect();
            assert_eq!(left, ["third"], "{length} letters, {strategy:?}");
        }
    }

    /// A folder of the user's can be called `.long` too: the copies of its files
    /// never take the place of the folder another file needs.
    #[test]
    fn a_folder_called_long_takes_no_other_files_place() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
        let second = "20260101-120000";
        let stem = "n".repeat(239);
        let names = [format!(".long/{stem}"), format!("{stem}~{second}")];
        for name in &names {
            write_file(&root.join(name), name);
            versioning.archive_at(&root.join(name), second).unwrap();
        }
        for name in &names {
            let listed = versioning.list_versions(name).unwrap();
            let read = |v: &VersionEntry| std::fs::read_to_string(&v.archive_path).unwrap();
            assert_eq!(listed.iter().map(read).collect::<Vec<_>>(), [name.as_str()]);
        }
    }

    /// The copy of one file can be where the folder of another's would go: the
    /// other has no copy there, and its own are listed.
    #[test]
    fn a_copy_in_the_place_of_a_folder_hides_no_version() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versioning =
            SyncVersioning::new(root, VersioningStrategy::TrashCan { max_age_days: 30 });
        let mut names = vec![".long/a.txt".to_string(), "b.txt".to_string()];
        for name in names.clone() {
            write_file(&root.join(&name), &name);
            let copy = versioning.archive(&root.join(&name)).unwrap();
            names.push(copy.file_name().unwrap().to_string_lossy().into_owned());
        }
        // Named as the copy of `.long/a.txt`, which is where its own folder for
        // long names would be.
        write_file(&root.join(&names[2]), &names[2]);
        versioning.archive(&root.join(&names[2])).unwrap();
        // In a folder named as the copy of `b.txt`: none can have been made.
        let none = format!("{}/c.txt", names[3]);
        let listed = |name: &str| {
            versioning.list_versions(name).map(|versions| {
                let read = |v: &VersionEntry| std::fs::read_to_string(&v.archive_path).unwrap();
                versions.iter().map(read).collect::<Vec<_>>()
            })
        };
        for name in &names[..3] {
            assert_eq!(listed(name), Ok(vec![name.clone()]), "{name}");
        }
        assert_eq!(listed(&none), Ok(Vec::new()), "{none}");
    }

    /// A copy of `a.txt` made `age` ago by its name, whose file has the date
    /// `file_age` ago: a copy keeps the date of the original on some platforms.
    fn copy_made(root: &Path, age: chrono::Duration, file_age: chrono::Duration) -> PathBuf {
        let now = Utc::now();
        let stamp = (now - age).format("%Y%m%d-%H%M%S");
        let path = root.join(format!(".aeroversions/a~{stamp}.txt"));
        write_file(&path, "copy");
        let date = std::time::SystemTime::from(now - file_age);
        filetime::set_file_mtime(&path, date.into()).unwrap();
        path
    }

    /// The age of a copy is the one its name tells, not the date of the file:
    /// that can be the date of the original.
    #[test]
    fn the_cleanups_by_age_read_the_time_in_the_name() {
        use chrono::Duration;
        for strategy in [
            VersioningStrategy::TrashCan { max_age_days: 30 },
            VersioningStrategy::Staggered,
        ] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            // Copies of an old file, and one whose file has the date of today.
            let today = copy_made(root, Duration::hours(1), Duration::days(400));
            let last_week = copy_made(root, Duration::days(7), Duration::days(400));
            let long_ago = copy_made(root, Duration::days(60), Duration::zero());
            SyncVersioning::new(root, strategy.clone())
                .cleanup()
                .unwrap();
            let left = [&today, &last_week, &long_ago].map(|path| path.exists());
            let expected = [true, true, strategy == VersioningStrategy::Staggered];
            assert_eq!(left, expected, "{strategy:?}");
        }
    }

    /// Copies of the same second are told apart by their number.
    #[test]
    fn the_cleanup_by_count_keeps_the_last_copy_of_a_second() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let versions = root.join(".aeroversions");
        for number in ["", "-1", "-2", "-10"] {
            write_file(&versions.join(format!("a~20260101-120000{number}.txt")), "");
        }
        SyncVersioning::new(root, VersioningStrategy::Simple { max_copies: 1 })
            .cleanup()
            .unwrap();
        let left: Vec<_> = std::fs::read_dir(&versions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["a~20260101-120000-10.txt"]);
    }

    /// However often it runs, a staggered cleanup leaves a copy for each of the
    /// hours, days and weeks that had one.
    #[test]
    fn a_staggered_cleanup_can_run_as_often_as_it_likes() {
        use chrono::TimeZone;
        for hours_between in [1, 3, 24, 25] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            let versioning = SyncVersioning::new(root, VersioningStrategy::Staggered);
            let start = Utc.with_ymd_and_hms(2026, 3, 2, 0, 30, 0).unwrap();
            let mut now = start;
            for hour in 0..24 * 40 {
                now = start + TimeDelta::hours(hour);
                let stamp = now.format("%Y%m%d-%H%M%S");
                write_file(&root.join(format!(".aeroversions/a~{stamp}.txt")), "");
                if hour % hours_between == 0 {
                    versioning.cleanup_at(now).unwrap();
                }
            }
            versioning.cleanup_at(now).unwrap();
            let again = versioning.cleanup_at(now).unwrap();
            assert_eq!(again.deleted_count, 0, "every {hours_between} h");
            let days: HashSet<_> = versioning
                .list_versions("a.txt")
                .unwrap()
                .iter()
                .map(|copy| (now - made_at(&copy.archived_at).unwrap().0).num_days())
                .collect();
            let missing: Vec<_> = (0..30).filter(|day| !days.contains(day)).collect();
            assert!(
                missing.is_empty(),
                "every {hours_between} h: no copy of {missing:?} days ago"
            );
            assert!(
                days.iter().any(|day| *day > 30),
                "every {hours_between} h: {days:?}"
            );
        }
    }

    /// A week ends on Sunday: the copies of a Sunday and of the Monday after it
    /// are of two weeks, those of the Monday and of the Sunday six days later of
    /// one.
    #[test]
    fn a_staggered_cleanup_keeps_a_copy_of_each_calendar_week() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let stamps = ["20260104-120000", "20260105-120000", "20260111-120000"];
        for stamp in stamps {
            write_file(&root.join(format!(".aeroversions/a~{stamp}.txt")), "");
        }
        let now = made_at("20260401-120000").unwrap().0;
        let versioning = SyncVersioning::new(root, VersioningStrategy::Staggered);
        versioning.cleanup_at(now).unwrap();
        let left = versioning.list_versions("a.txt").unwrap();
        let left: Vec<_> = left.iter().map(|copy| copy.archived_at.as_str()).collect();
        assert_eq!(left, [stamps[2], stamps[0]]);
    }

    /// Without versions there is nothing to clean up, and no folder is read: it
    /// can be away.
    #[test]
    fn a_cleanup_without_versions_reads_no_folder() {
        let tmp = tempdir().unwrap();
        let away = SyncVersioning::new(&tmp.path().join("away"), VersioningStrategy::Disabled);
        assert_eq!(away.cleanup().unwrap().deleted_count, 0);
    }

    /// What is past the rule as of a time does not change with what is saved
    /// later: the user may take a while to answer about it.
    #[test]
    fn a_later_copy_does_not_change_what_was_past_the_rule() {
        let asked = made_at("20260301-120000").unwrap().0;
        for strategy in [
            VersioningStrategy::Simple { max_copies: 1 },
            VersioningStrategy::Staggered,
        ] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            let save = |stamp: &str| {
                write_file(&root.join(format!(".aeroversions/a~{stamp}.txt")), "");
            };
            let versioning = SyncVersioning::new(root, strategy.clone());
            let past = || -> Vec<_> {
                let (copies, _) = versioning.expired(asked).unwrap();
                copies.into_iter().map(|copy| copy.path).collect()
            };
            save("20260301-113000");
            save("20260301-114500");
            let before = past();
            assert_eq!(before.len(), 1, "{strategy:?}");
            save("20260301-120500");
            save("20260301-121000");
            assert_eq!(past(), before, "{strategy:?}");
        }
    }

    /// A file that is no copy is never cleaned up.
    #[test]
    fn a_cleanup_leaves_what_is_no_copy() {
        for strategy in [
            VersioningStrategy::TrashCan { max_age_days: 30 },
            VersioningStrategy::Simple { max_copies: 0 },
            VersioningStrategy::Staggered,
        ] {
            let tmp = tempdir().unwrap();
            let root = tmp.path();
            let mine = ["mine.txt", "a~20269999-120000.txt"]
                .map(|name| root.join(".aeroversions").join(name));
            for path in &mine {
                write_file(path, "mine");
                filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(0, 0)).unwrap();
            }
            SyncVersioning::new(root, strategy.clone())
                .cleanup()
                .unwrap();
            assert!(mine.iter().all(|path| path.exists()), "{strategy:?}");
        }
    }

    fn is_stamp(text: &str) -> bool {
        let digits = |part: &str, n| part.len() == n && part.bytes().all(|b| b.is_ascii_digit());
        let mut parts = text.splitn(3, '-');
        parts.next().is_some_and(|p| digits(p, 8)) && parts.next().is_some_and(|p| digits(p, 6))
    }
}
