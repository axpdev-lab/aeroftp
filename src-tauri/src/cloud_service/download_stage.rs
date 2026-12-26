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
//! A [`LOCK`] file in the folder says it is AeroCloud's. The app and the CLI
//! can sync the same folder at once, and so can another computer that shares
//! the disk, so a download holds the folder in two ways, both of which end with
//! its process: its name is reserved on this computer
//! ([`crate::providers::temp_reservation`]), and the lock file is locked, which
//! the other computers see. Some disks have no lock to ask (NFS) or do not say
//! which file is locked. There each computer writes in a folder of its own
//! inside this one, and leaves the rest alone. Nothing is removed from a folder
//! without the lock file, or while another process holds it.

use super::LocalFileState;
use crate::providers::temp_reservation::{self, Reservation};
use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};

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

/// How long to wait for another process that is saving [`computer_id_in`].
const ID_WAIT: Duration = Duration::from_secs(5);

/// What a download may replace: the file at its destination, or none.
#[derive(Debug)]
pub(super) enum Destination {
    Absent,
    Held(Box<LocalFileState>),
}

impl Destination {
    /// A name this disk does not accept holds nothing: the download fails on
    /// it and says why.
    pub(super) fn read(path: &Path) -> std::io::Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(Self::Held(Box::new(LocalFileState::of(path, &meta)))),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidFilename) => {
                Ok(Self::Absent)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether `path` still holds this. One that cannot be looked at does not.
    pub(super) fn is_still_at(&self, path: &Path) -> bool {
        Self::read(path).is_ok_and(|now| self.is_kept_by(&now))
    }

    /// Whether the destination is the same in `now`, a later look at it.
    fn is_kept_by(&self, now: &Self) -> bool {
        match (self, now) {
            (Self::Absent, Self::Absent) => true,
            (Self::Held(before), Self::Held(now)) => before.is_kept_by(now),
            _ => false,
        }
    }
}

/// The open folder. Closed, it is removed unless it holds the part of an
/// interrupted download.
pub(super) struct Stage {
    dir: PathBuf,
    /// Where the downloads are: `dir`, or this computer's folder in it.
    files: PathBuf,
    /// Open for as long as the folder is in use: the lock is on it.
    lock: Option<File>,
    /// Whether the lock is known to hold the folder against every computer.
    /// Without it nothing outside `files` is removed.
    locked: bool,
    /// The folder's name on this computer, given back after everything else.
    reserved: Reservation,
}

/// What asking for the folder gave.
enum Taken {
    Ours(Stage),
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
                Taken::Ours(stage) => {
                    if !stage.locked {
                        match create_private_dir(&stage.files) {
                            // Its last user removed the folder around it.
                            Err(e) if e.kind() == ErrorKind::NotFound => continue,
                            made => made?,
                        }
                    }
                    stage.remove_leftovers(false);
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
        let Some(reserved) = temp_reservation::reserve(dir)? else {
            return Ok(Taken::Busy);
        };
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
                Ok(()) => match crate::file_identity::path_names(&path, &file)? {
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
        Ok(Taken::Ours(Self {
            dir: dir.to_path_buf(),
            files: if locked {
                dir.to_path_buf()
            } else {
                dir.join(this_computer())
            },
            lock: Some(file),
            locked,
            reserved,
        }))
    }

    /// Whether no other process has `files`.
    fn alone(&self) -> bool {
        self.locked || self.reserved.excludes_other_processes()
    }

    /// See [`remove_leftovers`]. Nothing goes that another process may use, and
    /// nothing through a link, which could lead anywhere.
    fn remove_leftovers(&self, old_parts: bool) {
        let is_a_folder = std::fs::symlink_metadata(&self.files).is_ok_and(|meta| meta.is_dir());
        if is_a_folder && self.alone() {
            remove_leftovers(&self.files, old_parts);
        }
    }

    /// Remove what this download leaves empty: its folder, if nothing is in it.
    fn remove_if_empty(&mut self) {
        if !self.locked {
            // Only a folder with nothing in it goes; the one around it can be
            // in use by another computer.
            if self.alone() {
                let _ = std::fs::remove_dir(&self.files);
            }
            return;
        }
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

    /// Where the provider writes the file meant for `destination`. The name is
    /// the same: a bulk download finds each file by it.
    pub(super) fn path_for(&self, destination: &Path) -> PathBuf {
        self.files.join(destination.file_name().unwrap_or_default())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.remove_if_empty();
        // Closing the file is not enough: a process started meanwhile holds
        // the lock too until its program runs, and the next download found the
        // folder in use.
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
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

/// The name of this computer's own folder in the one several computers use. It
/// stays the same, so that a resume finds its part, and does not say the name
/// of the computer to whoever reads the disk.
///
/// Two computers can have one name, and two can share one home folder, or have
/// copies of it: the folder is named after the identifier the system has for
/// this computer, its name, and an identifier saved with the app's data. What
/// the system does not give is left out: a name made up at every start would
/// not find the part of an interrupted download again, nor remove it. Without
/// the saved one the folder lasts as long as this process.
fn this_computer() -> &'static str {
    static NAMED: LazyLock<String> = LazyLock::new(|| {
        let id = data_dir()
            .and_then(|dir| computer_id_in(&dir))
            .unwrap_or_else(|e| {
                tracing::warn!("this computer has no saved identifier: {e}");
                new_id()
            });
        folder_name(&id, &machine_id(), &host_name())
    });
    &NAMED
}

fn folder_name(id: &str, machine: &[u8], host: &[u8]) -> String {
    let whole = [id.as_bytes(), machine, host].join(&0);
    blake3::hash(&whole).to_hex()[..16].to_string()
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The identifier saved in `dir`, made there the first time, and again if the
/// file does not hold one. The app and the CLI can both be the first: its name
/// is reserved from the last look to the new file, so that one makes it and
/// the other reads it. Another computer that shares `dir` does not see that:
/// of two new files one stays, and both read it.
fn computer_id_in(dir: &Path) -> std::io::Result<String> {
    computer_id_waiting(dir, || std::thread::sleep(Duration::from_millis(10)))
}

/// [`computer_id_in`], which calls `wait` each time it finds another one
/// making the file.
///
/// On Windows a file that is removed while another process still has it open
/// refuses every access to its name until that one closes it: this starts over.
fn computer_id_waiting(dir: &Path, wait: impl Fn()) -> std::io::Result<String> {
    let asked = Instant::now();
    loop {
        match computer_id_once(dir, asked, &wait) {
            Err(e)
                if cfg!(any(windows, test))
                    && e.kind() == ErrorKind::PermissionDenied
                    && asked.elapsed() <= ID_WAIT =>
            {
                wait()
            }
            answer => return answer,
        }
    }
}

fn computer_id_once(dir: &Path, asked: Instant, wait: &impl Fn()) -> std::io::Result<String> {
    let path = dir.join("computer-id");
    let saved = || match std::fs::read_to_string(&path) {
        Ok(id) => Ok(uuid::Uuid::try_parse(&id).is_ok().then_some(id)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => Ok(None),
        Err(e) => Err(e),
    };
    if let Some(id) = saved()? {
        return Ok(id);
    }
    std::fs::create_dir_all(dir)?;
    let _reserved = loop {
        if let Some(reserved) = temp_reservation::reserve(&path)? {
            break reserved;
        }
        if asked.elapsed() > ID_WAIT {
            return Err(ErrorKind::WouldBlock.into());
        }
        wait();
    };
    if let Some(id) = saved()? {
        return Ok(id);
    }
    // One that holds no identifier.
    let _ = std::fs::remove_file(&path);
    let mut new = tempfile::NamedTempFile::new_in(dir)?;
    new.write_all(new_id().as_bytes())?;
    new.as_file().sync_all()?;
    match new.persist_noclobber(&path) {
        Err(e) if e.error.kind() != ErrorKind::AlreadyExists => Err(e.error),
        _ => saved()?.ok_or_else(|| ErrorKind::InvalidData.into()),
    }
}

#[cfg(not(test))]
fn data_dir() -> std::io::Result<PathBuf> {
    crate::portable::app_data_dir().map_err(std::io::Error::other)
}

/// The tests never touch the user's.
#[cfg(test)]
fn data_dir() -> std::io::Result<PathBuf> {
    static DIR: LazyLock<tempfile::TempDir> =
        LazyLock::new(|| tempfile::tempdir().expect("a data folder for the tests"));
    Ok(DIR.path().to_path_buf())
}

/// What the system tells this computer from any other by, empty if it does not
/// say (some containers have none). It is not in the app's data, nor in the
/// home folder. Only a hash of it is ever written ([`folder_name`]).
fn machine_id() -> Vec<u8> {
    #[cfg(target_os = "macos")]
    {
        let mut id = [0u8; 16];
        let wait = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        // SAFETY: `id` has the 16 bytes the call writes, and `wait` is read
        // only during it.
        let read = unsafe { libc::gethostuuid(id.as_mut_ptr(), &wait) };
        if read == 0 {
            id.to_vec()
        } else {
            Vec::new()
        }
    }
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY};
        winreg::RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(
                r"SOFTWARE\Microsoft\Cryptography",
                KEY_READ | KEY_WOW64_64KEY,
            )
            .and_then(|key| key.get_value::<String, _>("MachineGuid"))
            .unwrap_or_default()
            .into_bytes()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .iter()
        .find_map(|path| std::fs::read(path).ok().filter(|id| !id.is_empty()))
        .unwrap_or_default()
}

/// The name of this computer, empty if the system does not give it.
fn host_name() -> Vec<u8> {
    #[cfg(unix)]
    {
        let mut name = [0u8; 256];
        // SAFETY: `name` is writable for the length given, one byte short of
        // its own, so what is written always ends with a zero.
        let read = unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) };
        if read != 0 {
            return Vec::new();
        }
        name.into_iter().take_while(|c| *c != 0).collect()
    }
    #[cfg(not(unix))]
    std::env::var_os("COMPUTERNAME")
        .unwrap_or_default()
        .into_encoded_bytes()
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
}

/// Remove from a folder found by the scan of a cycle what a crash left, and
/// the parts nobody came back for. One another process is using, and one that
/// is not AeroCloud's, stay as they are.
pub(super) fn sweep(dir: &Path) {
    if let Ok(Taken::Ours(stage)) = Stage::take(dir, false) {
        stage.remove_leftovers(true);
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
    if matches!(before, Destination::Absent) {
        match crate::rename_no_replace(staged, destination) {
            Ok(()) => return Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
            // This volume can only check, then move.
            Err(e) if crate::is_no_replace_unavailable(&e) => {}
            Err(e) => return Err(e),
        }
    }
    if !before.is_kept_by(&Destination::read(destination)?) {
        return Ok(false);
    }
    std::fs::rename(staged, destination).map(|()| true)
}

#[cfg(test)]
#[path = "download_stage_tests.rs"]
mod tests;
