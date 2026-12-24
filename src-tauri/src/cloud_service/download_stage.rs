// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Where AeroCloud's downloads land before they take their place.
//!
//! A provider that writes the user's path renames its file over whatever is
//! there when the download ends, and AeroCloud looked at that path only before
//! the download began: a file saved meanwhile was replaced, with nobody there
//! to see it. AeroCloud gives the provider a private folder next to the
//! destination instead, and puts the finished file in place itself, only when
//! the destination is still what it was before the download.
//!
//! The folder has one fixed name, so an interrupted download finds its part
//! again, and what a crash left is found and removed. Scans and watchers skip
//! it ([`crate::providers::atomic_write::is_download_staging_dir_name`]).

use super::LocalFileState;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The folder's name, in every folder AeroCloud downloads into.
///
/// Its two ends are there for older versions, which know nothing of it: run
/// again on the same folder, they would send a half-done part to the server.
/// The watcher and incremental cycle of 4.2.9 skip a folder by its beginning,
/// Proton's own here, but its full scan does not have that rule: it skips a
/// name that ends like a vault lock, whatever the user excludes. Neither that
/// version nor this one removes a folder it finds by either end.
pub(super) const NAME: &str = ".aeroftp-proton-dl-aerocloud.aerolock";

/// How long the part of an interrupted download is kept for its resume.
const PARTS_KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// What a download may replace: the file at its destination, or none.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Destination {
    Absent,
    Held(LocalFileState),
}

impl Destination {
    /// A name this disk does not accept holds nothing: the download fails on
    /// it and says why.
    pub(super) fn read(path: &Path) -> std::io::Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(Self::Held(LocalFileState::of(&meta))),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidFilename) => {
                Ok(Self::Absent)
            }
            Err(e) => Err(e),
        }
    }
}

/// The open folder. Closed, it is removed unless it holds the part of an
/// interrupted download.
pub(super) struct Stage {
    dir: PathBuf,
}

impl Stage {
    /// The folder next to the files of `parent`, without the finished files a
    /// crash left in it: AeroCloud runs one download, or one group, at a time.
    pub(super) fn open(parent: &Path) -> std::io::Result<Self> {
        let dir = parent.join(NAME);
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut private = builder;
            private.mode(0o700);
            private
        };
        match builder.create(&dir) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                // Never written through a link, which could lead anywhere.
                if !std::fs::symlink_metadata(&dir)?.is_dir() {
                    return Err(e);
                }
                remove_leftovers(&dir, false);
            }
            made => made?,
        }
        Ok(Self { dir })
    }

    /// Where the provider writes the file meant for `destination`. The name is
    /// the same: a bulk download finds each file by it.
    pub(super) fn path_for(&self, destination: &Path) -> PathBuf {
        self.dir.join(destination.file_name().unwrap_or_default())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Refused by the system while it holds anything.
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// Remove a folder found by the scan of a cycle, with no download running:
/// what a crash left, and parts nobody came back for.
pub(super) fn sweep(dir: &Path) {
    remove_leftovers(dir, true);
    let _ = std::fs::remove_dir(dir);
}

/// Remove the finished files of `dir`, and with `old_parts` its parts once the
/// newest is older than [`PARTS_KEPT_FOR`]. Folders are a provider's own.
fn remove_leftovers(dir: &Path, old_parts: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut parts = Vec::new();
    let mut newest: Option<SystemTime> = None;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            continue;
        }
        let path = entry.path();
        if crate::providers::atomic_write::is_download_temp_path(&path.to_string_lossy()) {
            newest = newest.max(meta.modified().ok());
            parts.push(path);
        } else if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!("AeroCloud: a finished download left behind stays: {e}");
        }
    }
    let expired = newest
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age > PARTS_KEPT_FOR);
    if old_parts && expired {
        for part in parts {
            let _ = std::fs::remove_file(part);
        }
    }
}

/// Move `staged` to `destination` if that is still `before`. `Ok(false)`, with
/// `staged` left where it is, when it holds something else now.
///
/// Where there was no file the move itself refuses to replace one. Where there
/// was one, no system call replaces a file only if it is unchanged: the check
/// is the last step before the move, and an instant stays between the two.
pub(super) fn publish(
    staged: &Path,
    destination: &Path,
    before: &Destination,
) -> std::io::Result<bool> {
    if *before == Destination::Absent {
        match crate::rename_no_replace(staged, destination) {
            Ok(()) => return Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
            // This volume can only check, then move.
            Err(e) if crate::is_no_replace_unavailable(&e) => {}
            Err(e) => return Err(e),
        }
    }
    if Destination::read(destination)? != *before {
        return Ok(false);
    }
    std::fs::rename(staged, destination).map(|()| true)
}

#[cfg(test)]
#[path = "download_stage_tests.rs"]
mod tests;
