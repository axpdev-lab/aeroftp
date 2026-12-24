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
//!
//! A [`LOCK`] file in the folder says it is AeroCloud's, and the system's lock
//! on it, which ends with the process, that a download is using it: the app and
//! the CLI can sync the same folder at once. Nothing is removed from a folder
//! without that file, or while another process holds it.

use super::LocalFileState;
use std::collections::HashMap;
use std::fs::{File, TryLockError};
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

/// The lock file in the folder. No download can land on it: a scan excludes a
/// name that ends so ([`crate::sync_exclude`]), in any case.
const LOCK: &str = "aerocloud.aerolock";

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
    /// Open for as long as the folder is in use: the lock is on it.
    lock: Option<File>,
}

/// What asking for the folder gave.
enum Taken {
    /// The folder, and whether the system's lock is known to hold it: where
    /// the volume has no locks (see [`lock_may_wait`]) or does not identify its
    /// files, nobody knows of the others, and nothing is removed.
    Ours(Stage, bool),
    /// Another process is using it.
    Busy,
    /// It holds something, and not our lock file.
    NotOurs,
    /// Whoever used it removed it between two steps.
    Gone,
}

impl Stage {
    /// The folder next to the files of `parent`, without the finished files a
    /// crash left in it: AeroCloud runs one download, or one group, at a time.
    /// `None` while another process is using it.
    pub(super) fn open(parent: &Path) -> std::io::Result<Option<Self>> {
        let dir = parent.join(NAME);
        for _ in 0..10 {
            create_private_dir(&dir)?;
            match Self::take(&dir, true)? {
                Taken::Ours(stage, locked) => {
                    if locked {
                        remove_leftovers(&dir, false);
                    }
                    return Ok(Some(stage));
                }
                Taken::Busy => return Ok(None),
                Taken::NotOurs => {
                    return Err(std::io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!(
                            "{} holds files AeroCloud did not put there; move it elsewhere",
                            dir.display()
                        ),
                    ))
                }
                Taken::Gone => {}
            }
        }
        // It changed hands at every look.
        Ok(None)
    }

    /// Ask for the folder `dir`; one without our lock file only if `make_it`
    /// is set and it is empty, as a crash right after its creation leaves it.
    fn take(dir: &Path, make_it: bool) -> std::io::Result<Taken> {
        let path = dir.join(LOCK);
        let file = match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => return Ok(Taken::NotOurs),
            Ok(_) => open_lock(&path, false),
            Err(e) if e.kind() == ErrorKind::NotFound && make_it => {
                match std::fs::read_dir(dir).map(|mut entries| entries.next().is_none()) {
                    Ok(true) => open_lock(&path, true),
                    // Made by another process between the two looks.
                    Ok(false) if path.try_exists()? => return Ok(Taken::Gone),
                    Ok(false) => return Ok(Taken::NotOurs),
                    Err(e) => Err(e),
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Taken::NotOurs),
            Err(e) => Err(e),
        };
        let file = match file {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Taken::Gone),
            Err(e) => return Err(e),
        };
        let locked = if lock_may_wait(dir) {
            false
        } else {
            match file.try_lock() {
                Ok(()) => match still_names(&path, &file)? {
                    // Locked after its last user removed it, it guards nothing.
                    Some(false) => return Ok(Taken::Gone),
                    Some(true) => true,
                    None => false,
                },
                Err(TryLockError::WouldBlock) => return Ok(Taken::Busy),
                Err(TryLockError::Error(e))
                    if crate::user_partitions::file_locks_unavailable(&e) =>
                {
                    false
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
        };
        let stage = Self {
            dir: dir.to_path_buf(),
            lock: Some(file),
        };
        Ok(Taken::Ours(stage, locked))
    }

    /// Where the provider writes the file meant for `destination`. The name is
    /// the same: a bulk download finds each file by it.
    pub(super) fn path_for(&self, destination: &Path) -> PathBuf {
        self.dir.join(destination.file_name().unwrap_or_default())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let lock = self.dir.join(LOCK);
        let only_the_lock = std::fs::read_dir(&self.dir).is_ok_and(|mut entries| {
            entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == LOCK))
        });
        if only_the_lock {
            // Removed while it is held, so that nobody takes a folder that goes.
            let _ = std::fs::remove_file(&lock);
            if std::fs::remove_dir(&self.dir).is_ok() {
                return;
            }
            // Some Windows volumes keep the name of an open file until it is
            // closed.
            self.lock = None;
            if std::fs::remove_dir(&self.dir).is_ok() {
                return;
            }
        }
        // The folder stays, and stays known as AeroCloud's.
        let _ = open_lock(&lock, true);
    }
}

/// Create `dir` for this user alone, or accept the one there: never a link,
/// which could lead anywhere.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut private = builder;
        private.mode(0o700);
        private
    };
    match builder.create(dir) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => match std::fs::symlink_metadata(dir) {
            Ok(meta) if !meta.is_dir() => Err(e),
            Err(gone) if gone.kind() != ErrorKind::NotFound => Err(gone),
            _ => Ok(()),
        },
        made => made,
    }
}

fn open_lock(path: &Path, create: bool) -> std::io::Result<File> {
    let mut options = File::options();
    options.write(true).create(create).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Whether `path` still names the lock file `file`, or `None` where the volume
/// does not identify its files, as some of Windows.
fn still_names(path: &Path, file: &File) -> std::io::Result<Option<bool>> {
    #[cfg(test)]
    if NO_FILE_ID_HERE.get() {
        return Ok(None);
    }
    let named = match open_lock(path, false) {
        Ok(named) => named,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Some(false)),
        Err(e) => return Err(e),
    };
    let id = crate::transfer_dag::held_file_id;
    Ok(id(&named).zip(id(file)).map(|(named, held)| named == held))
}

/// Whether a lock asked for without waiting can wait all the same, for as long
/// as a server does not answer: NFS. There the folder is used without a lock.
fn lock_may_wait(dir: &Path) -> bool {
    #[cfg(test)]
    if NO_LOCK_HERE.get() {
        return true;
    }
    #[cfg(target_os = "linux")]
    return rustix::fs::statfs(dir)
        .is_ok_and(|stat| stat.f_type as u32 == libc::NFS_SUPER_MAGIC as u32);
    #[cfg(target_os = "macos")]
    return rustix::fs::statfs(dir).is_ok_and(|stat| {
        let nfs = b"nfs\0".iter();
        stat.f_fstypename
            .iter()
            .zip(nfs)
            .all(|(a, b)| *a as u8 == *b)
    });
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = dir;
        false
    }
}

#[cfg(test)]
thread_local! {
    /// The volume of this test thread is one of [`lock_may_wait`].
    static NO_LOCK_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The volume of this test thread does not identify its files.
    static NO_FILE_ID_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Remove from a folder found by the scan of a cycle what a crash left, and
/// the parts nobody came back for. One another process is using, and one that
/// is not AeroCloud's, stay as they are.
pub(super) fn sweep(dir: &Path) {
    if let Ok(Taken::Ours(stage, true)) = Stage::take(dir, false) {
        remove_leftovers(&stage.dir, true);
    }
}

/// Remove the finished files of `dir`, and with `old_parts` each download left
/// half done whose newest file is older than [`PARTS_KEPT_FOR`]: its part and
/// the record a resume reads go together. Folders are a provider's own.
fn remove_leftovers(dir: &Path, old_parts: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut downloads: HashMap<PathBuf, (Option<SystemTime>, Vec<PathBuf>)> = HashMap::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() || entry.file_name() == LOCK {
            continue;
        }
        let path = entry.path();
        if crate::providers::atomic_write::is_download_temp_path(&path.to_string_lossy()) {
            // All the files of one download share their name up to its ending.
            let (newest, files) = downloads.entry(path.with_extension("")).or_default();
            *newest = (*newest).max(meta.modified().ok());
            files.push(path);
        } else if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!("AeroCloud: a finished download left behind stays: {e}");
        }
    }
    if !old_parts {
        return;
    }
    let expired = |newest: SystemTime| newest.elapsed().is_ok_and(|age| age > PARTS_KEPT_FOR);
    for (newest, files) in downloads.into_values() {
        if newest.is_some_and(expired) {
            for file in files {
                let _ = std::fs::remove_file(file);
            }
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
