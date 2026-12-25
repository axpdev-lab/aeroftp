// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Who is writing a download temporary, where its file cannot say.
//!
//! On a local Linux filesystem a writer locks its temporary, and one found
//! unlocked is a leftover (see [`super::atomic_write::temp_claim`]). Elsewhere
//! (macOS, Windows, network and some FUSE disks) no lock is taken on it, so a
//! temporary a crash left looked like a live one, and every later download of
//! the file was refused until it was removed by hand.
//!
//! There the writer holds a [`Reservation`] of the temporary's name: an entry
//! in a list of this process, and the system's lock on a small file in a
//! private folder of the user, on a local disk, which the app and the CLI both
//! see. The system ends that lock with its process, so a crash leaves nothing
//! reserved.
//!
//! A lock file goes with its reservation. It is made, locked, unlocked and
//! removed only under the lock of one more file, [`GUARD`], which is never
//! removed: nobody can lock a file that is being removed while another makes a
//! new one of the same name. What a crash leaves is removed by the next process
//! that reserves something.
//!
//! Two computers that write one file on a shared disk do not see each other's
//! reservations, nor do two programs with different private folders (a sandboxed
//! package and a CLI installed on its own). The writers check their temporary
//! before they publish it for that case.

use crate::credential_store::{lock_file_waiting, out_of_files, FileLockError, HeldLock};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

/// The file whose lock covers every change of the others in the folder.
const GUARD: &str = "guard";

/// How long to wait for [`GUARD`]: it is held for a few file operations.
const GUARD_WAIT: Duration = Duration::from_secs(2);

/// The names this process has reserved.
#[derive(Default)]
struct Held {
    names: HashSet<PathBuf>,
    /// Whether this process has removed what earlier ones left.
    swept: bool,
}

fn held() -> MutexGuard<'static, Held> {
    static HELD: LazyLock<Mutex<Held>> = LazyLock::new(Mutex::default);
    // The list is whole after every step, whatever panicked in between.
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// A temporary's name, reserved until this is dropped.
#[derive(Debug)]
pub(crate) struct Reservation {
    name: PathBuf,
    /// The lock file and its lock. `None` where the folder of the lock files
    /// cannot be used: other processes then do not see this reservation, nor
    /// this one theirs.
    lock: Option<(PathBuf, HeldLock)>,
}

impl Reservation {
    /// Whether no other process of this user has the name either.
    pub(crate) fn excludes_other_processes(&self) -> bool {
        self.lock.is_some()
    }
}

/// Reserve the name `temp`, or `None` while someone else has it, or may have
/// it: another process keeps the [`GUARD`]. Without a file descriptor left it
/// is an error: who has the name cannot be asked.
pub(crate) fn reserve(temp: &Path) -> Result<Option<Reservation>> {
    reserve_in(folder(), temp)
}

fn reserve_in(folder: Result<PathBuf>, temp: &Path) -> Result<Option<Reservation>> {
    let name = name_of(temp, cfg!(any(target_os = "macos", windows)))?;
    let mut held = held();
    if held.names.contains(&name) {
        return Ok(None);
    }
    let lock = match folder.and_then(|folder| lock_name(&folder, &name, &mut held.swept)) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => return Ok(None),
        Err(e) if out_of_files(&e) => return Err(e),
        Err(e) => {
            tracing::debug!("{} is reserved in this process only: {e}", temp.display());
            None
        }
    };
    held.names.insert(name.clone());
    Ok(Some(Reservation { name, lock }))
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut held = held();
        if let Some((path, lock)) = self.lock.take() {
            unlock_name(&path, lock);
        }
        held.names.remove(&self.name);
    }
}

/// End the lock `lock_name` took and remove its file. Without the guard the
/// file stays, unlocked, for the next sweep.
fn unlock_name(path: &Path, lock: HeldLock) {
    let guard = path.parent().map(lock_guard);
    if matches!(guard, Some(Ok(Some(_)))) {
        let _ = std::fs::remove_file(path);
    }
    drop(lock);
    drop(guard);
}

/// Take the lock file of `name` in `folder`, or `None` while another process
/// has it, or the guard.
fn lock_name(folder: &Path, name: &Path, swept: &mut bool) -> Result<Option<(PathBuf, HeldLock)>> {
    let Some(_guard) = lock_guard(folder)? else {
        return Ok(None);
    };
    if !std::mem::replace(swept, true) {
        sweep(folder);
    }
    let digest = Sha256::digest(name.as_os_str().as_encoded_bytes());
    let path = folder.join(format!("{}.lock", hex::encode(digest)));
    match lock_file_waiting(&path, Duration::ZERO) {
        Ok(lock) => Ok(Some((path, lock))),
        Err(FileLockError::Busy) => Ok(None),
        Err(FileLockError::Open(e) | FileLockError::Lock(e)) => Err(e),
    }
}

/// Take the lock of the [`GUARD`] in `folder`, or `None` while another process
/// has it, for longer than [`GUARD_WAIT`].
fn lock_guard(folder: &Path) -> Result<Option<HeldLock>> {
    match lock_file_waiting(&folder.join(GUARD), GUARD_WAIT) {
        Ok(guard) => Ok(Some(guard)),
        Err(FileLockError::Busy) => Ok(None),
        Err(FileLockError::Open(e) | FileLockError::Lock(e)) => Err(e),
    }
}

/// Remove the lock files nobody holds, which a crash left. Under the guard.
fn sweep(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().is_some_and(|ending| ending == "lock") {
            if let Ok(_lock) = lock_file_waiting(&path, Duration::ZERO) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// The one name of the file `temp` names: its folder resolved, links included,
/// and never the temporary itself. Where disks do not tell upper from lower
/// case (`folded`), nor the two ways Unicode writes an accent, the name does
/// not either: two files a volume does tell apart then share a reservation, and
/// the second download is refused while the first one runs.
fn name_of(temp: &Path, folded: bool) -> Result<PathBuf> {
    let name = temp
        .file_name()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "a download temporary has a name"))?;
    let parent = match temp.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let path = std::fs::canonicalize(parent)?.join(name);
    if !folded {
        return Ok(path);
    }
    use unicode_normalization::UnicodeNormalization;
    let folded: String = path.to_string_lossy().to_lowercase().nfc().collect();
    Ok(PathBuf::from(folded))
}

/// The folder of the lock files, one per user.
#[cfg(not(test))]
fn folder() -> Result<PathBuf> {
    let base = crate::credential_store::claim_lock_folder()
        .ok_or_else(|| Error::new(ErrorKind::NotFound, "no private folder for download locks"))?;
    #[cfg(unix)]
    // SAFETY: getuid never fails and has no preconditions.
    let name = format!("aeroftp-downloads-{}", unsafe { libc::getuid() });
    #[cfg(not(unix))]
    let name = "aeroftp-downloads";
    private_folder(&base.join(name))
}

/// The tests never touch the user's.
#[cfg(test)]
fn folder() -> Result<PathBuf> {
    static BASE: LazyLock<tempfile::TempDir> =
        LazyLock::new(|| tempfile::tempdir().expect("a folder for the locks of the tests"));
    private_folder(&BASE.path().join("aeroftp-downloads"))
}

/// Create `dir` for this user alone, or accept the one there: a real folder,
/// of this user, that nobody else can enter. In a shared temporary folder
/// another user could otherwise make it first and hold every lock. On Linux
/// also one whose disk takes locks without waiting for a server.
fn private_folder(dir: &Path) -> Result<PathBuf> {
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut private = builder;
        private.mode(0o700);
        private
    };
    match builder.create(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = std::fs::symlink_metadata(dir)?;
    let private = meta.is_dir() && {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid never fails and has no preconditions.
            meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    if !private {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("{} is not a private folder of this user", dir.display()),
        ));
    }
    #[cfg(target_os = "linux")]
    if !super::atomic_write::temp_claim::locks_usable(&dir.join(GUARD)) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            format!("{} is on a network disk", dir.display()),
        ));
    }
    Ok(dir.to_path_buf())
}

/// Hold `temp` as another process of this user does: its lock file, and
/// nothing in the list of this one.
#[cfg(test)]
pub(crate) fn hold_as_another_process(temp: &Path) -> HeldLock {
    let name = name_of(temp, cfg!(any(target_os = "macos", windows))).unwrap();
    let (_, lock) = lock_name(&folder().unwrap(), &name, &mut true)
        .unwrap()
        .expect("setup: the name is free");
    lock
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock_files(folder: &Path) -> usize {
        std::fs::read_dir(folder)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().file_name() != GUARD)
            .count()
    }

    #[test]
    fn a_reserved_name_is_refused_until_its_holder_ends_and_leaves_no_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let locks = private_folder(&dir.path().join("locks")).unwrap();
        let temp = dir.path().join("f.bin.aerotmp");
        let reserve = || reserve_in(Ok(locks.clone()), &temp).unwrap();
        let first = reserve().expect("nobody has it");
        assert!(first.excludes_other_processes());
        assert_eq!(lock_files(&locks), 1, "setup: one lock file");
        assert!(reserve().is_none(), "a name in use was given again");
        drop(first);
        assert_eq!(lock_files(&locks), 0, "the lock file stays");
        assert!(reserve().is_some(), "a name given back is refused");
    }

    #[test]
    fn a_name_another_process_holds_is_refused_until_that_process_ends() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.bin.aerotmp");
        let elsewhere = hold_as_another_process(&temp);
        assert!(reserve(&temp).unwrap().is_none(), "taken from its holder");
        // The system ends the lock with the process; its file stays.
        drop(elsewhere);
        assert!(
            reserve(&temp).unwrap().is_some(),
            "a process that ended keeps the name"
        );
    }

    /// CodeRabbit 5052569114 on #1789: a guard another process kept gave the
    /// name to this one alone, and the other then took its live temporary for
    /// a leftover. Neither does the lack of a file descriptor give it.
    #[test]
    fn a_name_nobody_can_ask_about_is_not_given() {
        let dir = tempfile::tempdir().unwrap();
        let locks = private_folder(&dir.path().join("locks")).unwrap();
        let temp = dir.path().join("f.bin.aerotmp");
        let guard = lock_guard(&locks).unwrap().expect("setup: a free guard");
        let given = reserve_in(Ok(locks.clone()), &temp).unwrap();
        assert!(given.is_none(), "the guard is busy: {given:?}");
        drop(guard);
        let given = reserve_in(Ok(locks.clone()), &temp).unwrap();
        assert!(given.is_some_and(|given| given.excludes_other_processes()));

        #[cfg(unix)]
        let code = libc::EMFILE;
        #[cfg(not(unix))]
        let code = 4;
        let given = reserve_in(Err(Error::from_raw_os_error(code)), &temp);
        assert!(given.is_err(), "no descriptor left: {given:?}");
    }

    /// Without the folder a process still knows its own downloads, and says
    /// that it does not know of the others.
    #[test]
    fn without_a_private_folder_the_name_is_reserved_in_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.bin.aerotmp");
        let none = || Err(Error::from(ErrorKind::PermissionDenied));
        let first = reserve_in(none(), &temp).unwrap().expect("nobody has it");
        assert!(!first.excludes_other_processes());
        assert!(reserve_in(none(), &temp).unwrap().is_none());
        drop(first);
        assert!(reserve_in(none(), &temp).unwrap().is_some());
    }

    #[test]
    fn what_a_crash_left_in_the_folder_goes_and_a_held_lock_stays() {
        let dir = tempfile::tempdir().unwrap();
        let locks = private_folder(&dir.path().join("locks")).unwrap();
        let (held, lock) = lock_name(&locks, Path::new("/a/held"), &mut true)
            .unwrap()
            .unwrap();
        let left = locks.join("left.lock");
        std::fs::write(&left, b"").unwrap();
        let other = lock_name(&locks, Path::new("/a/other"), &mut false).unwrap();
        assert!(other.is_some());
        assert!(!left.exists(), "a lock file nobody holds stays");
        assert!(held.exists(), "a held lock file was removed");
        drop(lock);
    }

    /// A lock file goes while others ask for the same name: nobody may lock
    /// the one that goes while another makes a new one.
    #[test]
    fn a_name_has_one_holder_at_a_time_while_its_lock_file_comes_and_goes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let locks = private_folder(&dir.path().join("locks")).unwrap();
        let (holders, taken) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while taken.load(Ordering::SeqCst) < 200 {
                        // As a process of its own: no list is shared.
                        let Ok(Some((path, lock))) =
                            lock_name(&locks, Path::new("/a/f.bin"), &mut true)
                        else {
                            std::thread::yield_now();
                            continue;
                        };
                        assert_eq!(holders.fetch_add(1, Ordering::SeqCst), 0, "two holders");
                        std::thread::yield_now();
                        holders.fetch_sub(1, Ordering::SeqCst);
                        taken.fetch_add(1, Ordering::SeqCst);
                        unlock_name(&path, lock);
                    }
                });
            }
        });
    }

    #[test]
    fn a_name_is_the_same_however_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("Real");
        std::fs::create_dir(&real).unwrap();
        let name = |path: &Path, folded| name_of(path, folded).unwrap();
        let temp = real.join("F.bin.aerotmp");
        assert_eq!(
            name(&temp, false),
            name(&real.join("..").join("Real").join("F.bin.aerotmp"), false)
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert_eq!(name(&temp, false), name(&link.join("F.bin.aerotmp"), false));
        }
        let lower = real.join("f.BIN.aerotmp");
        assert_ne!(name(&temp, false), name(&lower, false));
        assert_eq!(name(&temp, true), name(&lower, true));
        // An accent in one character, and in two.
        assert_eq!(
            name(&real.join("\u{e9}.aerotmp"), true),
            name(&real.join("e\u{301}.aerotmp"), true)
        );
    }

    /// In a shared temporary folder another user could make the folder first,
    /// or put a link there.
    #[cfg(unix)]
    #[test]
    fn a_folder_others_can_enter_or_a_link_is_not_used_for_the_locks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let made = private_folder(&dir.path().join("made")).unwrap();
        let mode = std::fs::metadata(&made).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(private_folder(&made).is_ok(), "its own folder is refused");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&made, &link).unwrap();
        assert!(private_folder(&link).is_err(), "a link was followed");
        std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_folder(&made).is_err(), "an open folder was used");
    }
}
