//! W2.3: `StreamingAtomicWriter`: chunk-driven counterpart of
//! `write_atomic_chunked`, which lives in this file too (both atomic write
//! paths are owned by the writer module since the A1 crate tranche).
//!
//! Where `write_atomic_chunked` takes a fully-materialized `&[u8]`,
//! `StreamingAtomicWriter` exposes the `AsyncWrite` trait so producers
//! that emit reconstructed bytes incrementally
//! (`engine_adapter::apply_delta_streaming`, W2.2) can write straight to
//! disk without buffering the whole reconstructed file in memory. This
//! is the missing primitive the W2.5 `download_inner` integration needs
//! to delete the `AERORSYNC_MAX_IN_MEMORY_BYTES` cap on the download
//! path.
//!
//! # Atomicity model
//!
//! The writer opens `<target>.aerotmp` and writes to it. The caller
//! drives the bytes through `AsyncWrite::poll_write`. `finalize`
//! commits with the same shape used by `write_atomic_chunked`:
//!
//!   1. `flush` + `sync_all` on the temp.
//!   2. drop the file handle (cross-platform safety on rename).
//!   3. optional `chmod` (Unix only) and `mtime` on the temp.
//!   4. `rename` temp → target. This is the atomic cutover.
//!
//! On a kill-9 between `new()` and `finalize()`:
//! * the original `target` is untouched (we never wrote to it directly),
//! * the `.aerotmp` is left on disk as an orphan,
//! * the next CLI `cleanup` sweep removes orphans.
//!
//! **Drop intentionally does NOT remove the temp file.** Doing so would
//! require synchronous I/O in `Drop`, which is incompatible with the
//! tokio runtime, and would also paper over crashes that the cleanup
//! tool is designed to surface. The orphan is the diagnostic.
//!
//! # Temp path naming
//!
//! The plan documents `target.with_extension("aerotmp")`. That helper
//! *replaces* the extension, which would map both `data.csv` and
//! `data.json` to the same `data.aerotmp` and silently destroy one of
//! them. We instead **append** `.aerotmp` so `data.csv` becomes
//! `data.csv.aerotmp`: same naming convention used by
//! `temp_path_for` (minus its uniqueness salt).
//! The single-`.aerotmp`-per-target shape is intentional: it gives the
//! W2.3 acceptance test 7 (orphan recovery via truncate) a deterministic
//! filename to find, and it matches the kill-9 invariant the test pins.
//!
//! # Concurrency
//!
//! Two writers targeting the same `target` will race on the same
//! `.aerotmp` filename. This is acceptable because the only production
//! caller (W2.5 `download_inner`) is gated by the sync orchestration
//! layer, which never concurrently downloads the same destination file.
//! `write_atomic_chunked` carries a per-instance pid/counter/nanos salt
//! for that reason; `StreamingAtomicWriter` deliberately does not, so the
//! orphan cleanup story stays simple.

// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

#![cfg(feature = "aerorsync")]

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWrite, AsyncWriteExt};

/// Suffix appended to the destination path while a write is in progress.
/// The rename onto the final path is the atomic commit. Shared with
/// `delta_transport_impl` (symlink temp names and tests) so the two atomic
/// write paths keep one suffix.
pub(crate) const TEMP_SUFFIX: &str = ".aerotmp";

/// Suffix of the temporary of a [`StreamingAtomicWriter`]. It is not the one of
/// AeroFTP's other downloads: the file there can be a part that one of them
/// means to go on from. It ends as theirs does, so what skips or cleans those
/// does the same with this one.
const STREAMING_TEMP_SUFFIX: &str = ".aerodelta.aerotmp";

/// Counter used to salt the per-instance temp suffix so two concurrent
/// AeroFTP processes (or two threads in the same app) downloading to the
/// same path do not contend on the same `.aerotmp` filename.
static TEMP_SUFFIX_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Names [`StreamingAtomicWriter::create_exclusive_in`] tries before it gives
/// up. Each name is new (the counter moves), so a clash means a file was
/// already there under a name this process had not used yet: a few tries
/// cover that, and a destination that refuses every one is not retried
/// for ever.
const EXCLUSIVE_TEMP_ATTEMPTS: usize = 8;

/// The rename that ends a download.
pub type Rename = Box<dyn FnOnce() -> io::Result<()> + Send>;
/// Runs a [`Rename`], or answers with the error that keeps the file it would
/// have replaced. The second argument closes the writer's handle on the file: it is
/// for after the rename, in the same step, as some disks give a written file its
/// date only then. Not to be called when the rename did not run.
pub type Publish = Box<dyn FnOnce(Rename, &mut dyn FnMut()) -> io::Result<()> + Send>;
/// For the finished file and the name it is about to take.
type PublishGate = fn(written: &Path, target: &Path) -> Publish;

/// Who runs the rename with which a finished download takes the name of the file
/// it replaces. This module names no type of the application, so it is a function
/// set once; with none set, every file is published.
static PUBLISH_GATE: OnceLock<PublishGate> = OnceLock::new();

/// Hand each rename that ends a download from now on to what `gate` answers. The
/// first one set stays.
pub fn set_publish_gate(gate: PublishGate) {
    let _ = PUBLISH_GATE.set(gate);
}

/// The question, `rename` and its outcome as one step, which ends as a whole
/// also when its await is dropped: the gate is asked before that step is queued,
/// so it knows of the download that waits. An answer that is an error means that
/// the file at `target` must stay: `rename` does not run.
pub(crate) async fn publish_through_gate(
    written: &Path,
    target: &Path,
    rename: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    let mut no_writer = None;
    publish_through_gate_and_close(written, target, rename, &mut no_writer).await
}

/// [`publish_through_gate`] for a writer that holds the file until it has its name.
/// `writer` is closed in that same step, and is still there when the rename did not
/// run.
async fn publish_through_gate_and_close(
    written: &Path,
    target: &Path,
    rename: impl FnOnce() -> io::Result<()> + Send + 'static,
    writer: &mut Option<ClaimedFile>,
) -> io::Result<()> {
    let publish = PUBLISH_GATE.get().map(|gate| gate(written, target));
    let mut held = writer.take();
    let step = tokio::task::spawn_blocking(move || {
        let mut close = || {
            if let Some(mut file) = held.take() {
                // Renamed over the target: the guard has nothing to remove.
                file.remove_on_drop = None;
            }
        };
        let published = match publish {
            Some(publish) => publish(Box::new(rename), &mut close),
            None => rename(),
        };
        if published.is_ok() {
            close();
        }
        (published, held)
    });
    let (published, held) = step.await.map_err(io::Error::other)?;
    *writer = held;
    published
}

/// Open the temporary at `temp` for this writer, claimed, and empty it.
///
/// The rules are those of AeroFTP's other download writers; this module keeps its
/// own copy because it may not name the application's code. The writer holds an exclusive lock on the file for
/// as long as it writes (it goes with the handle): one whose lock is held is
/// a live writer's, and is refused with `AlreadyExists` instead of being
/// truncated under it; one whose lock is free is stale, and is reused. The
/// name must still point at the file the lock was taken on, or another
/// writer replaced it in between. Linux only, on a local filesystem (see
/// `locks_usable`); elsewhere, and where the filesystem cannot lock, the file
/// is opened as before these locks. It is never opened through a link (see
/// `open_temp`).
fn claim_temp(temp: &Path) -> io::Result<ClaimedFile> {
    claim_temp_with(temp, |file| file.try_lock())
}

/// [`claim_temp`] with the lock given, so a test can act between the open and
/// the lock.
fn claim_temp_with(
    temp: &Path,
    lock: impl Fn(&std::fs::File) -> Result<(), std::fs::TryLockError>,
) -> io::Result<ClaimedFile> {
    let file = open_temp(temp)?;
    // Windows takes no lock (see above).
    #[cfg(not(unix))]
    let _ = &lock;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut locked = false;
    #[cfg(unix)]
    if locks_usable(temp) {
        match lock(&file) {
            Ok(()) => {
                use std::os::unix::fs::MetadataExt;
                locked = true;
                let (open, named) = (file.metadata()?, std::fs::symlink_metadata(temp)?);
                if open.dev() != named.dev() || open.ino() != named.ino() {
                    return Err(replaced(temp));
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(in_use(temp)),
            Err(std::fs::TryLockError::Error(_)) => {}
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Restrict the claimed fd to owner-only before truncation or writing,
        // even when reusing a leftover temporary created with wider permissions.
        if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            if locked {
                let _ = file.unlock();
            }
            return Err(e);
        }
    }
    if let Err(e) = file.set_len(0) {
        if locked {
            let _ = file.unlock();
        }
        return Err(e);
    }
    Ok(ClaimedFile {
        remove_on_drop: Some(TempRemoval::Claimed(temp.to_path_buf())),
        file: Some(tokio::fs::File::from_std(file)),
        locked,
    })
}

/// The file this writer writes through, and its claim on it. The claim ends
/// when this is dropped, unlocked, not when the last descriptor of the file
/// closes: a child another thread spawns holds a copy of every descriptor of
/// the process until it execs, and the lock belongs to the open file
/// description that copy shares, so a claim ended by the close alone stayed
/// held into the next writer of the file. It is unlocked only where the claim
/// took a lock (on a network mount an unlock is a call to the server), and
/// not while a write is still landing: tokio answers a write once it has
/// handed it to a blocking thread, which holds the file until the write is
/// done, and an unlock then would let another writer take the temporary while
/// that write goes into it. The claim then ends with the close, once the write
/// is done.
struct ClaimedFile {
    /// Always present: taken only by `Drop`.
    file: Option<tokio::fs::File>,
    locked: bool,
    /// The temporary, removed when the file is dropped unless the rename
    /// disarmed it. A dropped future (a cancelled download) runs no cleanup
    /// code of its own, and this is the one owner of the file from the moment
    /// it is claimed or created, inside the blocking task: nobody else has to
    /// find out by its name whose it is.
    remove_on_drop: Option<TempRemoval>,
}

/// How a writer's own temporary is removed by its guard.
enum TempRemoval {
    /// By its path, while it is still claimed: released first, another writer
    /// of the target could take it and lose it here.
    Claimed(PathBuf),
    /// By its name in the directory it was made in
    /// ([`StreamingAtomicWriter::create_exclusive_in`]), whatever path names
    /// that directory now. `shown` is the path it had, for tests.
    Exclusive {
        dir: std::sync::Arc<cap_std::fs::Dir>,
        name: std::ffi::OsString,
        #[cfg_attr(not(test), allow(dead_code))]
        shown: PathBuf,
    },
}

/// The directory a writer of [`StreamingAtomicWriter::create_exclusive_in`]
/// works in, and the names it uses there.
struct BoundTemp {
    dir: std::sync::Arc<cap_std::fs::Dir>,
    temp_name: std::ffi::OsString,
    name: std::ffi::OsString,
}

impl std::ops::Deref for ClaimedFile {
    type Target = tokio::fs::File;

    fn deref(&self) -> &tokio::fs::File {
        self.file.as_ref().expect("a writer keeps its file")
    }
}

impl std::ops::DerefMut for ClaimedFile {
    fn deref_mut(&mut self) -> &mut tokio::fs::File {
        self.file.as_mut().expect("a writer keeps its file")
    }
}

impl Drop for ClaimedFile {
    fn drop(&mut self) {
        let file = self.file.take();
        #[cfg(unix)]
        if let Some(TempRemoval::Claimed(temp)) = &self.remove_on_drop {
            let _ = std::fs::remove_file(temp);
        }
        if let Some(file) = file.filter(|_| self.locked) {
            // `try_into_std` fails exactly while an operation holds the file.
            if let Ok(file) = file.try_into_std() {
                let _ = file.unlock();
            }
        }
        // Closed first: Windows refuses to delete a file still open here.
        match self.remove_on_drop.take() {
            #[cfg(not(unix))]
            Some(TempRemoval::Claimed(temp)) => {
                let _ = std::fs::remove_file(temp);
            }
            Some(TempRemoval::Exclusive { dir, name, shown }) => {
                #[cfg(test)]
                tests::count_guard_removal(&shown);
                let _ = shown;
                let _ = dir.remove_file(name);
            }
            _ => {}
        }
    }
}

/// Open the temporary at `temp` to write it, created if absent, never
/// through a link. No writer writes through one, and the symlink commit
/// makes its link under a name of its own, so a link at the name is a
/// leftover: an earlier version made the commit's link there, and one killed
/// before its rename left it pointing wherever the peer chose. Opened through,
/// it had the claim empty the file it points to where no lock is taken, and
/// create a missing one. It is removed as a link (see `remove_leftover_link`)
/// and the open is tried once more.
fn open_temp(temp: &Path) -> io::Result<std::fs::File> {
    let open = || {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            // Open the reparse point itself. A normal Windows open follows
            // it successfully, before the caller's set_len can reject it.
            // Keep these Win32 values local: this module is also built by
            // the standalone core crate, without the application's windows
            // dependency.
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            std::os::windows::fs::OpenOptionsExt::custom_flags(
                &mut options,
                FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let file = options.open(temp)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            // Inspect the opened handle, not the path: a substitution after
            // the open cannot turn this into a truncation of another file.
            if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::other(
                    "Refusing a reparse point at the download temporary",
                ));
            }
        }
        Ok(file)
    };
    match open() {
        // The name is looked at, not the error: a link fails the open with
        // ELOOP on Linux and macOS, and with EMLINK on FreeBSD.
        Err(_) if is_link(temp) => {
            remove_leftover_link(temp)?;
            open()
        }
        opened => opened,
    }
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|found| found.file_type().is_symlink())
}

/// Remove the leftover link at `temp` (see `open_temp`), if the name still
/// holds one. Two writers that find the same leftover both go to remove it,
/// and the one that looked first would remove by its name the temporary the
/// other made there in between. A link takes no lock, so the look and the
/// removal are made together under a lock on the folder, held for those two
/// steps only, which every remover of such a link takes (the application's
/// writers too, in its copy of these rules). Where the claim takes no lock,
/// neither does this, nor where the folder's lock cannot be taken (see
/// `lock_folder`).
fn remove_leftover_link(temp: &Path) -> io::Result<()> {
    remove_leftover_link_with(temp, || {})
}

/// [`remove_leftover_link`] with a step run between the look and the
/// removal, so a test can act in between.
fn remove_leftover_link_with(temp: &Path, between: impl FnOnce()) -> io::Result<()> {
    #[cfg(unix)]
    let folder = if locks_usable(temp) {
        lock_folder(temp)
    } else {
        None
    };
    let removed = remove_if_link(temp, between);
    #[cfg(unix)]
    if let Some(folder) = folder {
        // Ended by an unlock, not by the close (see `ClaimedFile`).
        let _ = folder.unlock();
    }
    removed
}

/// The folder `temp` is in, opened and locked, or `None` where it cannot
/// be: a folder this process may write but not read cannot be opened, and a
/// filesystem can refuse the lock. The removal then goes on without it, as
/// the claim goes on without a lock it cannot take, rather than leaving the
/// link to refuse every later claim of the file.
#[cfg(unix)]
fn lock_folder(temp: &Path) -> Option<std::fs::File> {
    let folder = std::fs::File::open(folder_of(temp)).ok()?;
    folder.lock().ok()?;
    Some(folder)
}

fn remove_if_link(temp: &Path, between: impl FnOnce()) -> io::Result<()> {
    if !is_link(temp) {
        return Ok(());
    }
    between();
    unless_gone(std::fs::remove_file(temp))
}

/// The folder `path` is in.
#[cfg(unix)]
fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Remove a stale temporary at `temp`, by the rules of [`claim_temp`], for
/// a writer that does not write it (the symlink commit, whose link has a name
/// of its own) and would otherwise leave it behind. One a live writer holds,
/// or one put at the name while it was opened, is refused with
/// `AlreadyExists`; a stale one is removed while this call holds its lock; a
/// link is removed as a link (see `open_temp`). Where the claim takes no lock
/// nothing tells a live temporary from a stale one, and it is left alone.
#[cfg(unix)]
pub(crate) fn remove_temp_unless_live(temp: &Path) -> io::Result<()> {
    remove_temp_unless_live_with(temp, |file| file.try_lock())
}

/// [`remove_temp_unless_live`] with the lock given, so a test can have it
/// fail.
#[cfg(unix)]
fn remove_temp_unless_live_with(
    temp: &Path,
    lock: impl Fn(&std::fs::File) -> Result<(), std::fs::TryLockError>,
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let found = match std::fs::symlink_metadata(temp) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        found => found?,
    };
    if found.file_type().is_symlink() {
        return remove_leftover_link(temp);
    }
    if !found.is_file() || !locks_usable(temp) {
        return Ok(());
    }
    // Read only: the lock needs no more, and a temporary a writer killed after
    // giving it the peer's mode (`finalize` sets it before the rename) can be
    // read-only. O_NONBLOCK: a FIFO put at the name since the look would
    // otherwise hold the open.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(temp)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        file => file?,
    };
    match lock(&file) {
        Ok(()) => {
            let removed = remove_locked(temp, &file);
            // Ended by an unlock, not by the close, as a writer's claim is
            // (see `ClaimedFile`): a temporary whose removal failed stays at
            // the name, and a child spawned meanwhile, which holds a copy of
            // the descriptor until it execs, would keep it locked against the
            // next writer.
            let _ = file.unlock();
            removed
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(in_use(temp)),
        Err(std::fs::TryLockError::Error(_)) => Ok(()),
    }
}

/// Remove `temp` if the name still points at `file`, which the caller holds
/// locked.
#[cfg(unix)]
fn remove_locked(temp: &Path, file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let open = file.metadata()?;
    match std::fs::symlink_metadata(temp) {
        Ok(named) if named.dev() == open.dev() && named.ino() == open.ino() => {
            unless_gone(std::fs::remove_file(temp))
        }
        Ok(_) => Err(replaced(temp)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `done`, with a temporary that went away meanwhile taken as removed: its
/// own writer committed or removed it, and nothing is left to remove.
fn unless_gone(done: io::Result<()>) -> io::Result<()> {
    match done {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        done => done,
    }
}

/// The refusal of a temporary another writer is writing.
#[cfg(unix)]
fn in_use(temp: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "another download of this file is writing {}",
            temp.display()
        ),
    )
}

/// The refusal of a temporary whose name was taken over between its open
/// and its lock.
#[cfg(unix)]
fn replaced(temp: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "{} was replaced by another download while it was opened",
            temp.display()
        ),
    )
}

/// Whether locks are used where `path` lives (see `locks_usable_on`).
#[cfg(target_os = "linux")]
fn locks_usable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(dir) = std::ffi::CString::new(folder_of(path).as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `dir` is a NUL-terminated path, and `stat` is a writable buffer
    // of the size `statfs` fills.
    if unsafe { libc::statfs(dir.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return true;
    }
    // SAFETY: `statfs` returned 0, so it filled the buffer.
    let kind = unsafe { stat.assume_init() }.f_type;
    // A filesystem magic is 32 bits, whatever the width of `f_type`.
    locks_usable_on(kind as u32)
}

/// Whether a filesystem of this `statfs` type takes the locks: not
// NFS, where `flock` can block even when asked not to (Cargo skips it
// there too), and CIFS/SMB, where Linux 5.5 and later turn it into a
// whole-file SMB lock that is mandatory on Windows servers and most NAS
// shares: a second handle of the same process could no longer write, and
// the segmented engine writes its windows through handles of their own.
#[cfg(target_os = "linux")]
fn locks_usable_on(kind: u32) -> bool {
    const CIFS_MAGIC_NUMBER: u32 = 0xFF53_4D42;
    const SMB2_MAGIC_NUMBER: u32 = 0xFE53_4D42;
    const SMB_SUPER_MAGIC: u32 = 0x517B;
    ![
        libc::NFS_SUPER_MAGIC as u32,
        CIFS_MAGIC_NUMBER,
        SMB2_MAGIC_NUMBER,
        SMB_SUPER_MAGIC,
    ]
    .contains(&kind)
}

/// Only Linux says what a mount is (see the application's copy of these
/// rules): elsewhere the temporary goes unlocked, as before the locks.
#[cfg(all(unix, not(target_os = "linux")))]
fn locks_usable(_path: &Path) -> bool {
    false
}

/// The temporary of a [`StreamingAtomicWriter`] for `target`, which keeps the
/// original extension: `data.tar.gz` becomes `data.tar.gz.aerodelta.aerotmp`.
pub(crate) fn temp_path_for_streaming(target: &Path) -> PathBuf {
    temp_sibling(target, STREAMING_TEMP_SUFFIX)
}

/// The longest name file systems take, in bytes.
const NAME_MAX_BYTES: usize = 255;

/// The room a name keeps for a suffix: the longest of the download sidecars
/// AeroFTP writes next to a file (`.aerosegtmp`, 11 bytes), so all of them
/// share one stem.
const SUFFIX_ROOM: usize = 11;

/// Hex digits of the hash a cut name ends with: 128 bits of SHA-256.
const HASH_HEX_DIGITS: usize = 32;

/// The temporary of `target`: its name with `suffix`, in its folder. A name
/// near the 255-byte limit leaves no room for the suffix, and its temporary
/// could not be created although the file can: such a name is cut at a
/// character boundary and followed by `~` and the hash of the whole name, the
/// same on every run. AeroFTP's download writers name their temporaries the
/// same way (`util::temp_name`, which this module may not name); a test there
/// holds the two to the same names.
pub(crate) fn temp_sibling(target: &Path, suffix: &str) -> PathBuf {
    let room = suffix.len().max(SUFFIX_ROOM);
    let Some(name) = target
        .file_name()
        .filter(|name| name.len() + room > NAME_MAX_BYTES)
    else {
        let mut os: OsString = target.as_os_str().to_os_string();
        os.push(suffix);
        return PathBuf::from(os);
    };
    let whole = name.to_string_lossy();
    let mut cut = (NAME_MAX_BYTES - room - 1 - HASH_HEX_DIGITS).min(whole.len());
    while !whole.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut fitted = OsString::from(&whole[..cut]);
    fitted.push("~");
    let digest = <sha2::Sha256 as sha2::Digest>::digest(name.as_encoded_bytes());
    for byte in &digest[..HASH_HEX_DIGITS / 2] {
        fitted.push(format!("{byte:02x}"));
    }
    fitted.push(suffix);
    target.with_file_name(fitted)
}

/// Build a per-invocation temp path. U-14: the suffix carries the
/// process id, a monotonic counter, and the hi-res clock so two
/// concurrent transfers to the same `local_path` do not race on the
/// same `.aerotmp` filename. The shape is still human-readable and
/// collision-recovery friendly for the stale-temp path below. The
/// symlink commit (`delta_transport_impl`) makes its link under one too.
pub(crate) fn temp_path_for(local: &Path) -> PathBuf {
    let counter = TEMP_SUFFIX_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let suffix = format!(
        "{}.{}.{}.{}",
        TEMP_SUFFIX,
        std::process::id(),
        counter,
        nanos
    );
    temp_sibling(local, &suffix)
}

/// Error type for `write_atomic_chunked`. Splits "temp file never
/// opened" from "temp file partially written" so the caller can pick
/// the right `RsyncError` variant (the former still allows classic
/// fallback; the latter MUST NOT at the rename stage).
#[derive(Debug)]
pub enum WriteAtomicError {
    /// Failed before the temp file was successfully opened: includes
    /// `create_new` contention with a stale `.aerotmp` that could not be
    /// removed and re-opened, and initial metadata errors. No disk state
    /// changed on `local_path`.
    PreOpen(std::io::Error),
    /// Failed after the temp file was opened. `stage` distinguishes
    /// pre-rename failures (target untouched → classic fallback safe,
    /// U-13) from rename failures (user-visible cutover boundary →
    /// hard rejection).
    PostOpen {
        stage: &'static str,
        source: std::io::Error,
    },
}

/// Atomic-ish write of `data` to `local_path`:
///
/// 1. Open `<local_path>.aerotmp.<pid>.<counter>.<nanos>` with
///    `create_new` (U-14 uniqueness) and mode `0o600` on Unix so in-flight
///    content is never readable by other local users. If it already exists
///    (stale from a prior crash), remove it once and retry.
/// 2. Write `data` in chunks of `chunk_size` bytes; optionally sleep
///    `inter_chunk_delay` between chunks (test-only knob used to
///    reproduce a stable mid-write drop window).
/// 3. `sync_all()` the temp file: durability commit on the temp before
///    the rename that makes the new data visible under `local_path`.
/// 4. If `preserve_mode` is `Some(mode)`, apply `mode & 0o0777` to the temp
///    before rename (U-09) so the final inode keeps the caller-specified
///    perms without setuid/setgid/sticky bits. When `preserve_mode` is
///    `None`, the published file intentionally keeps mode `0o600` on Unix
///    rather than mutating or querying the process-wide `umask`; callers
///    that want group or world permissions must pass an explicit mode.
///    Skipped silently on non-unix.
/// 5. If `preserve_mtime` is provided, apply it to the temp before
///    rename so the final inode reflects the remote file-list metadata.
/// 6. `rename` onto `local_path`. Atomic within the same filesystem; an
///    `EXDEV` error surfaces as `PostOpen { stage: "rename" }`.
///
/// On any post-open failure the function best-effort `remove_file`s the
/// temp to avoid leaking it. If the caller's future is dropped mid-write
/// the temp may survive on disk but `local_path` is guaranteed to still
/// hold either the original contents or the new contents complete -
/// never half-written bytes (rename-last invariant).
pub async fn write_atomic_chunked(
    local_path: &Path,
    data: &[u8],
    chunk_size: usize,
    inter_chunk_delay: Option<Duration>,
    preserve_mode: Option<u32>,
    preserve_mtime: Option<(i64, Option<i32>)>,
) -> Result<(), WriteAtomicError> {
    write_atomic_chunked_core(
        local_path,
        data,
        chunk_size,
        inter_chunk_delay,
        preserve_mode,
        preserve_mtime,
        false,
    )
    .await
}

/// Sparse variant of [`write_atomic_chunked`]. Identical atomicity,
/// metadata-preservation and kill-9 invariants, but chunks that are
/// entirely zero are turned into filesystem holes (`seek` past them
/// instead of writing zeros) and the final length is fixed with
/// `set_len`, so a trailing run of zeros is also a hole.
///
/// This is the AeroRsync analogue of rsync's `--sparse`: the output is
/// byte-identical on read (a hole reads back as zeros) but consumes
/// fewer allocated blocks for files with large zero regions (VM images,
/// pre-allocated DB files, core dumps). Hole granularity is `chunk_size`
/// (sub-chunk zero runs are written literally), matching rsync's
/// block-granular sparse behaviour. Opt-in only: callers that want the
/// dense representation keep using [`write_atomic_chunked`].
pub async fn write_atomic_chunked_sparse(
    local_path: &Path,
    data: &[u8],
    chunk_size: usize,
    inter_chunk_delay: Option<Duration>,
    preserve_mode: Option<u32>,
    preserve_mtime: Option<(i64, Option<i32>)>,
) -> Result<(), WriteAtomicError> {
    write_atomic_chunked_core(
        local_path,
        data,
        chunk_size,
        inter_chunk_delay,
        preserve_mode,
        preserve_mtime,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn write_atomic_chunked_core(
    local_path: &Path,
    data: &[u8],
    chunk_size: usize,
    inter_chunk_delay: Option<Duration>,
    preserve_mode: Option<u32>,
    preserve_mtime: Option<(i64, Option<i32>)>,
    sparse: bool,
) -> Result<(), WriteAtomicError> {
    if chunk_size == 0 {
        return Err(WriteAtomicError::PreOpen(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "chunk_size must be > 0",
        )));
    }

    let tmp_path = temp_path_for(local_path);

    // Open with create_new. If a stale `.aerotmp` is in the way, remove
    // it once (this recovers from a prior crash between temp open and
    // rename) and retry. A second `AlreadyExists` is a real conflict -
    // another process is writing concurrently: and we bail with
    // `PreOpen` so the caller can pick a fallback.
    let mut open_opts = OpenOptions::new();
    open_opts.create_new(true).write(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let mut file = match open_opts.open(&tmp_path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if let Err(remove_err) = fs::remove_file(&tmp_path).await {
                return Err(WriteAtomicError::PreOpen(remove_err));
            }
            open_opts
                .open(&tmp_path)
                .await
                .map_err(WriteAtomicError::PreOpen)?
        }
        Err(e) => return Err(WriteAtomicError::PreOpen(e)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Enforce exact 0o600 on the opened fd so an owner-masking umask
        // (e.g. 0277) cannot strip owner bits from the documented default.
        if let Err(e) = file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .await
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path).await;
            return Err(WriteAtomicError::PostOpen {
                stage: "chmod",
                source: e,
            });
        }
    }

    let write_result = async {
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + chunk_size).min(data.len());
            let chunk = &data[offset..end];
            if sparse && chunk.iter().all(|&b| b == 0) {
                // Hole: advance the file cursor without writing. The gap
                // becomes an unallocated extent on sparse-capable
                // filesystems. `set_len` below fixes the final size so a
                // trailing hole keeps the correct length. Reads still
                // return zeros, so the file is byte-identical to `data`.
                file.seek(std::io::SeekFrom::Current(chunk.len() as i64))
                    .await
                    .map_err(|e| WriteAtomicError::PostOpen {
                        stage: "seek",
                        source: e,
                    })?;
            } else {
                file.write_all(chunk)
                    .await
                    .map_err(|e| WriteAtomicError::PostOpen {
                        stage: "write",
                        source: e,
                    })?;
            }
            offset = end;
            if let Some(d) = inter_chunk_delay {
                if offset < data.len() {
                    tokio::time::sleep(d).await;
                }
            }
        }
        if sparse {
            // Materialise the exact file length. Required when the file
            // ends on a hole (the last op was a seek, not a write, so
            // the on-disk size would stop at the last written byte). A
            // no-op when the final chunk was written densely.
            file.set_len(data.len() as u64)
                .await
                .map_err(|e| WriteAtomicError::PostOpen {
                    stage: "set_len",
                    source: e,
                })?;
        }
        file.flush().await.map_err(|e| WriteAtomicError::PostOpen {
            stage: "flush",
            source: e,
        })?;
        file.sync_all()
            .await
            .map_err(|e| WriteAtomicError::PostOpen {
                stage: "sync_all",
                source: e,
            })?;
        // Drop the handle before rename: on some Linux kernels a
        // pending-for-rename target behind a still-open write handle can
        // exhibit cache-coherency oddities. Cheap to drop explicitly.
        drop(file);
        // U-09: restore the caller-supplied mode onto the temp file
        // before the rename cutover. Post-rename chmod would be a race;
        // pre-rename chmod is fully atomic with the final inode.
        #[cfg(unix)]
        if let Some(mode) = preserve_mode {
            use std::os::unix::fs::PermissionsExt;
            // Mask to the ordinary rwx bits. `preserve_mode` reaches us from
            // the peer's file list, so the setuid/setgid/sticky bits in
            // 0o7000 are attacker-supplied: a hostile sender could ask us to
            // land a setuid binary. Harmless when we run as an ordinary user
            // (the file is ours, so setuid grants nothing new), but a real
            // escalation when aerorsync runs as root or a service account.
            // rclone reached the same conclusion in GHSA-945v-v9p3-v5xw.
            let perms = std::fs::Permissions::from_mode(mode & 0o0777);
            fs::set_permissions(&tmp_path, perms).await.map_err(|e| {
                WriteAtomicError::PostOpen {
                    stage: "chmod",
                    source: e,
                }
            })?;
        }
        #[cfg(not(unix))]
        let _ = preserve_mode;
        if let Some((secs, nanos)) = preserve_mtime {
            let nanos = nanos
                .filter(|n| (0..1_000_000_000).contains(n))
                .unwrap_or(0) as u32;
            let file_time = filetime::FileTime::from_unix_time(secs, nanos);
            filetime::set_file_mtime(&tmp_path, file_time).map_err(|e| {
                WriteAtomicError::PostOpen {
                    stage: "mtime",
                    source: e,
                }
            })?;
        }
        let (from, to) = (tmp_path.clone(), local_path.to_path_buf());
        publish_through_gate(&tmp_path, local_path, || std::fs::rename(from, to))
            .await
            .map_err(|e| WriteAtomicError::PostOpen {
                stage: "rename",
                source: e,
            })?;
        Ok(())
    }
    .await;

    if write_result.is_err() {
        // Best-effort cleanup; errors are swallowed (we are already on
        // the failure path). If rename already succeeded, `tmp_path`
        // is gone and this is a no-op.
        let _ = fs::remove_file(&tmp_path).await;
    }
    write_result
}

/// Streaming counterpart of `write_atomic_chunked`. Accepts incremental
/// `AsyncWrite` calls, commits atomically on `finalize`.
///
/// Constructed via `new(target)`. The caller then drives any
/// `AsyncWrite`-aware producer through it (e.g. the
/// `engine_adapter::apply_delta_streaming` helper, which writes into
/// the writer one delta op at a time). Once the producer signals EOS,
/// the caller invokes `finalize(mode, mtime)` to commit.
///
/// **Always call `finalize` on success.** Dropping without finalizing
/// leaves the `.aerotmp` orphan on disk by design: see the module
/// docstring. The original `target` is never modified by the writer
/// itself, only by the `rename` inside `finalize`.
pub struct StreamingAtomicWriter {
    target: PathBuf,
    temp: PathBuf,
    file: ClaimedFile,
    /// Set by [`StreamingAtomicWriter::create_exclusive_in`]: every step
    /// on the temporary and the rename go through that directory.
    bound: Option<BoundTemp>,
    bytes_written: u64,
    /// Set to `true` immediately before the rename inside `finalize`.
    /// Because `finalize` consumes `self`, no external observer can
    /// witness a `true` value through `committed()`; the field is kept
    /// for symmetry with `write_atomic_chunked`'s `local_committed`
    /// flag and so a future refactor that splits `finalize` across
    /// state transitions has a place to record the cutover.
    committed: bool,
}

impl StreamingAtomicWriter {
    /// Open `<target>.aerodelta.aerotmp` for writing with mode `0o600` on
    /// Unix (a reused stale temporary is tightened to `0o600` on the claimed
    /// fd before truncation or writing). One a killed session left is
    /// truncated rather than erroring out: this is the idempotent recovery
    /// path the W2.3 acceptance test 7 pins. One another writer is still
    /// writing is refused, not truncated (see `claim_temp`). It is removed
    /// when the writer is dropped, also when this call is dropped before it
    /// answers.
    ///
    /// The original `target` is **not** opened, modified, or even
    /// stat'd by `new`.
    pub async fn new(target: &Path) -> io::Result<Self> {
        let temp = temp_path_for_streaming(target);
        let claimed = temp.clone();
        let file = tokio::task::spawn_blocking(move || {
            let file = claim_temp(&claimed);
            #[cfg(test)]
            tests::created_hook(&claimed);
            file
        })
        .await
        .map_err(io::Error::other)??;
        Ok(Self {
            target: target.to_path_buf(),
            temp,
            file,
            bound: None,
            bytes_written: 0,
            committed: false,
        })
    }

    /// Open a temporary of `target` that this writer creates itself, for a
    /// caller whose peer chooses the final names of many files in one
    /// folder (the tree download). [`StreamingAtomicWriter::new`] takes
    /// one name for each target and reuses a file already there as a stale
    /// temporary; in a tree that name can be another entry of the same
    /// download, or a file of the user's, and reusing it empties it. Here
    /// the name carries the process id, a counter and the clock
    /// ([`temp_path_for`]) and is created with `create_new`, so a file
    /// already at the name is never opened: the next name is tried, at
    /// most [`EXCLUSIVE_TEMP_ATTEMPTS`] times. `create_new` also refuses a
    /// link at the name (`O_EXCL` does not follow one), so nothing is
    /// written through it. No lock is taken: no other writer can hold a
    /// file this one has just created.
    ///
    /// The file is owned by its removal guard from the moment `create_new`
    /// makes it, inside the blocking task: a caller that stops waiting (a
    /// cancel) drops the task's result when the task ends, and the guard
    /// removes the name.
    ///
    /// The `target` is in the directory `dir` holds: the temporary is made
    /// in that directory, and the steps of
    /// [`StreamingAtomicWriter::finalize`] on it, the rename onto the
    /// target's name and the removal of the temporary all go through
    /// `dir`, never through a path. A caller that checked `dir` is
    /// the directory it means (the tree download) therefore never writes
    /// into another one put at its path meanwhile. `target` gives the
    /// final name and the paths shown in messages.
    pub(crate) async fn create_exclusive_in(
        dir: std::sync::Arc<cap_std::fs::Dir>,
        target: &Path,
    ) -> io::Result<Self> {
        let name = target
            .file_name()
            .ok_or_else(|| io::Error::other("a tree entry has no file name"))?
            .to_os_string();
        let owned = target.to_path_buf();
        let held = std::sync::Arc::clone(&dir);
        let (temp, temp_name, file) = tokio::task::spawn_blocking(move || {
            let mut last = None;
            for _ in 0..EXCLUSIVE_TEMP_ATTEMPTS {
                let temp = temp_path_for(&owned);
                let temp_name = temp
                    .file_name()
                    .expect("a temporary name has a file name")
                    .to_os_string();
                let mut options = cap_std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                cap_std::fs::OpenOptionsExt::mode(&mut options, 0o600);
                match held.open_with(&temp_name, &options) {
                    Ok(file) => {
                        let std_file = file.into_std();
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            // Enforce exact 0o600 on the opened fd so an
                            // owner-masking umask cannot strip owner bits.
                            if let Err(e) =
                                std_file.set_permissions(std::fs::Permissions::from_mode(0o600))
                            {
                                drop(std_file);
                                let _ = held.remove_file(&temp_name);
                                return Err(e);
                            }
                        }
                        let claimed = ClaimedFile {
                            file: Some(tokio::fs::File::from_std(std_file)),
                            locked: false,
                            remove_on_drop: Some(TempRemoval::Exclusive {
                                dir: std::sync::Arc::clone(&held),
                                name: temp_name.clone(),
                                shown: temp.clone(),
                            }),
                        };
                        #[cfg(test)]
                        tests::created_hook(&owned);
                        return Ok((temp, temp_name, claimed));
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
                    Err(e) => return Err(e),
                }
            }
            Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
        })
        .await
        .map_err(io::Error::other)??;
        Ok(Self {
            target: target.to_path_buf(),
            temp,
            file,
            bound: Some(BoundTemp {
                dir,
                temp_name,
                name,
            }),
            bytes_written: 0,
            committed: false,
        })
    }

    /// Drop the temporary without committing it.
    pub(crate) async fn discard(self) {
        drop(self);
    }

    /// Total bytes successfully written through `AsyncWrite::poll_write`.
    /// Updated only when `poll_write` returns `Ready(Ok(n))`.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Whether `finalize` has reached the rename stage. Always `false`
    /// in user-observable scope because `finalize` consumes `self`;
    /// provided for symmetry with `write_atomic_chunked` and so the
    /// W2.3 acceptance test can pin the field's initial state.
    pub fn committed(&self) -> bool {
        self.committed
    }

    /// Path of the in-flight temp file. Exposed for tests and diagnostics.
    pub fn temp_path(&self) -> &Path {
        &self.temp
    }

    /// Commit the temp file as `target`:
    ///
    ///   1. `flush` + `sync_all` on the open handle.
    ///   2. if `mode` is `Some(mode)`, apply `mode & 0o0777` with `fchmod`
    ///      while the handle is still open (Unix only). ACL apply requires
    ///      chmod first: a later chmod would rewrite the mask. When `mode`
    ///      is `None`, the published file intentionally keeps the
    ///      temporary's `0o600` mode on Unix rather than querying the
    ///      process-wide `umask`; callers that want wider permissions must
    ///      pass an explicit mode.
    ///   3. apply the access ACL on the same file descriptor (Linux B2).
    ///   4. keep the handle, and with it the claim on the temp, through
    ///      the steps below, and on failure until the temp is removed.
    ///   5. apply `mtime` (seconds + nanoseconds) to the temp via the
    ///      `filetime` crate, matching `write_atomic_chunked` semantics.
    ///   6. apply `xattrs` to the temp (B3 / X.4). **Before rename**, so
    ///      a kill-9 never leaves a visible target without metadata.
    ///   7. `rename` temp → target.
    ///
    /// A writer of [`StreamingAtomicWriter::create_exclusive_in`] sets the
    /// time (5) and the xattrs (6) through its handle, renames (7) inside
    /// its directory handle, and on failure leaves the removal to its
    /// guard, which also goes through that handle.
    ///
    /// Returns any soft metadata-loss warnings (X.5 ENOTSUP path).
    /// Errors map to `WriteAtomicError::PostOpen { stage, source }` so
    /// the caller can route them through the same R3 cutover-boundary
    /// classification as `write_atomic_chunked` (a rename failure is a
    /// hard rejection, not a silent classic fallback).
    ///
    /// On any error, the temp is best-effort removed before returning,
    /// while it is still claimed.
    pub async fn finalize(
        self,
        mode: Option<u32>,
        mtime: Option<(i64, u32)>,
        xattrs: Option<Vec<crate::aerorsync::real_wire::XattrPair>>,
        acls: Option<crate::aerorsync::real_wire::FileListAcls>,
        fail_on_metadata_loss: bool,
    ) -> Result<Vec<String>, WriteAtomicError> {
        let Self {
            target,
            temp,
            file,
            bound,
            bytes_written: _,
            mut committed,
        } = self;
        let mut file = Some(file);
        let result = finalize_steps(
            &target,
            &temp,
            &mut file,
            bound.as_ref(),
            mode,
            mtime,
            xattrs.as_deref(),
            acls.as_ref(),
            fail_on_metadata_loss,
            &mut committed,
        )
        .await;
        // Renamed over the target, the file is closed already. Otherwise its guard
        // removes the temporary here.
        drop(file);
        result
    }
}

/// Drives the commit pipeline. Split into a free function so `finalize`
/// can consume `self` cleanly (destructuring up front) and still recover
/// the temp path for cleanup on the error arm.
#[allow(clippy::too_many_arguments)]
async fn finalize_steps(
    target: &Path,
    temp: &Path,
    writer: &mut Option<ClaimedFile>,
    bound: Option<&BoundTemp>,
    mode: Option<u32>,
    mtime: Option<(i64, u32)>,
    xattrs: Option<&[crate::aerorsync::real_wire::XattrPair]>,
    acls: Option<&crate::aerorsync::real_wire::FileListAcls>,
    fail_on_metadata_loss: bool,
    committed: &mut bool,
) -> Result<Vec<String>, WriteAtomicError> {
    use tokio::io::AsyncWriteExt;

    let file = writer.as_mut().expect("a writer keeps its file");
    file.flush().await.map_err(|e| WriteAtomicError::PostOpen {
        stage: "flush",
        source: e,
    })?;
    file.sync_all()
        .await
        .map_err(|e| WriteAtomicError::PostOpen {
            stage: "sync_all",
            source: e,
        })?;

    // The only writer is the ACL branch below, which is unix-only.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut warnings = Vec::new();
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        if let Some(mode) = mode {
            // Same masking rule as `write_atomic_chunked_core`: `mode` is the
            // peer's, so the setuid/setgid/sticky bits in 0o7000 are
            // attacker-supplied and must not survive onto the file we land.
            let masked = mode & 0o0777;
            // SAFETY: `file` is still open; fchmod on its fd cannot follow a
            // swapped path. The mode has already had setuid/setgid/sticky
            // stripped.
            let rc = unsafe { libc::fchmod(file.as_raw_fd(), masked as libc::mode_t) };
            if rc != 0 {
                return Err(WriteAtomicError::PostOpen {
                    stage: "chmod",
                    source: std::io::Error::last_os_error(),
                });
            }
        }
        if let Some(acls) = acls {
            use crate::aerorsync::acl_fs::{apply_access_acl_fd, AclApplyOutcome};
            // Reconstructing omitted USER/GROUP/OTHER/MASK bits needs the
            // file-list mode. Inventing 0 would fake a 000 ACL and can
            // clobber a chmod we just applied. Download always has a mode
            // when `-A` is on; refuse any other caller.
            let Some(acl_mode) = mode else {
                return Err(WriteAtomicError::PostOpen {
                    stage: "acl",
                    source: std::io::Error::other(
                        "ACL apply requires a file mode to reconstruct omitted object bits",
                    ),
                });
            };
            match apply_access_acl_fd(file.as_raw_fd(), acls, acl_mode, fail_on_metadata_loss) {
                AclApplyOutcome::Applied => {}
                AclApplyOutcome::Unsupported { warning } => warnings.push(warning),
                AclApplyOutcome::Failed { message } => {
                    return Err(WriteAtomicError::PostOpen {
                        stage: "acl",
                        source: std::io::Error::other(message),
                    });
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        if let Some(_acls) = acls {
            // Non-Unix never applies POSIX.1e ACLs. Fail closed rather than
            // reconstructing from a synthetic mode 0.
            return Err(WriteAtomicError::PostOpen {
                stage: "acl",
                source: std::io::Error::other(
                    crate::aerorsync::acl_fs::AclFsError::Unsupported.to_string(),
                ),
            });
        }
    }

    // The handle, and with it the claim on the temporary, is held past the
    // rename, and on failure past the removal: dropped before the time, the
    // extended attributes and the rename, it let another download take the
    // temporary as stale in between, and this writer then published that one's
    // half-written file (verification of #951).
    finalize_after_acl(
        target,
        temp,
        writer,
        bound,
        mtime,
        xattrs,
        fail_on_metadata_loss,
        committed,
        warnings,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finalize_after_acl(
    target: &Path,
    temp: &Path,
    writer: &mut Option<ClaimedFile>,
    bound: Option<&BoundTemp>,
    mtime: Option<(i64, u32)>,
    xattrs: Option<&[crate::aerorsync::real_wire::XattrPair]>,
    fail_on_metadata_loss: bool,
    committed: &mut bool,
    mut warnings: Vec<String>,
) -> Result<Vec<String>, WriteAtomicError> {
    // A bound writer sets the time and the xattrs through a duplicate of
    // its handle: the temporary's path may name something else by now.
    let file = writer.as_ref().expect("a writer keeps its file");
    let handle = match bound {
        Some(_) => Some(
            file.try_clone()
                .await
                .map_err(|e| WriteAtomicError::PostOpen {
                    stage: "mtime",
                    source: e,
                })?
                .into_std()
                .await,
        ),
        None => None,
    };
    if let Some((secs, nanos)) = mtime {
        let nanos = if nanos < 1_000_000_000 { nanos } else { 0 };
        let ft = filetime::FileTime::from_unix_time(secs, nanos);
        match &handle {
            Some(handle) => filetime::set_file_handle_times(handle, None, Some(ft)),
            None => filetime::set_file_mtime(temp, ft),
        }
        .map_err(|e| WriteAtomicError::PostOpen {
            stage: "mtime",
            source: e,
        })?;
    }

    // X.4: xattrs on the temp, before rename. Never after: that would
    // open a window where the target is visible without metadata.
    if let Some(pairs) = xattrs {
        use crate::aerorsync::xattr_fs::{apply_xattrs, apply_xattrs_by_handle, XattrApplyOutcome};
        let outcome = match &handle {
            Some(handle) => apply_xattrs_by_handle(handle, temp, pairs, fail_on_metadata_loss),
            None => apply_xattrs(temp, pairs, fail_on_metadata_loss),
        };
        match outcome {
            XattrApplyOutcome::Applied { .. } => {}
            XattrApplyOutcome::Unsupported { warnings: w } => warnings.extend(w),
            XattrApplyOutcome::Failed { message } => {
                return Err(WriteAtomicError::PostOpen {
                    stage: "xattr",
                    source: std::io::Error::other(message),
                });
            }
        }
    }

    // The file is closed when its last handle is.
    drop(handle);
    // Refused or failed, the temporary goes with its writer.
    *committed = true;
    match bound {
        Some(bound) => {
            let dir = std::sync::Arc::clone(&bound.dir);
            let (from, to) = (bound.temp_name.clone(), bound.name.clone());
            publish_through_gate_and_close(
                temp,
                target,
                move || dir.rename(&from, &dir, &to),
                writer,
            )
            .await
        }
        None => {
            let (from, to) = (temp.to_path_buf(), target.to_path_buf());
            publish_through_gate_and_close(temp, target, || std::fs::rename(from, to), writer).await
        }
    }
    .map_err(|e| WriteAtomicError::PostOpen {
        stage: "rename",
        source: e,
    })?;
    Ok(warnings)
}

impl AsyncWrite for StreamingAtomicWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let result = Pin::new(&mut *me.file).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &result {
            me.bytes_written += *n as u64;
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        Pin::new(&mut *me.file).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        Pin::new(&mut *me.file).poll_shutdown(cx)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    /// Test seam: a hook run once a temporary of `create_exclusive_in` exists,
    /// keyed by its target.
    pub(super) type CreatedHook = Box<dyn FnOnce() + Send>;

    pub(super) static CREATED_HOOKS: std::sync::Mutex<Vec<(PathBuf, CreatedHook)>> =
        std::sync::Mutex::new(Vec::new());

    pub(super) fn created_hook(target: &Path) {
        let hook = {
            let mut hooks = CREATED_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
            hooks
                .iter()
                .position(|(p, _)| p == target)
                .map(|i| hooks.remove(i).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Test seam: how many times a removal guard removed each temporary.
    pub(super) static GUARD_REMOVALS: std::sync::Mutex<Vec<PathBuf>> =
        std::sync::Mutex::new(Vec::new());

    pub(super) fn count_guard_removal(temp: &Path) {
        GUARD_REMOVALS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(temp.to_path_buf());
    }

    use super::*;

    /// CodeRabbit on #1648 (review 6427317053, inline and architecture): a
    /// tree file was created, published and removed by path, so a parent
    /// directory replaced while the delta was read received it. A writer
    /// made in a directory handle does every step through that handle: its
    /// file lands in the directory it was made in, wherever that is moved,
    /// a file of the directory now at the old path is left as it is, and a
    /// discarded or dropped writer leaves nothing behind in either.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_writer_made_in_a_directory_works_only_through_it() {
        use std::os::unix::fs::MetadataExt;
        use tokio::io::AsyncWriteExt;
        let root = tempfile::tempdir().unwrap();
        let d = root.path().join("d");
        std::fs::create_dir(&d).unwrap();
        let held = std::sync::Arc::new(
            cap_std::fs::Dir::open_ambient_dir(&d, cap_std::ambient_authority()).unwrap(),
        );
        let names = |p: &Path| {
            let mut v: Vec<_> = std::fs::read_dir(p)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            v.sort();
            v
        };
        let mut writer =
            StreamingAtomicWriter::create_exclusive_in(std::sync::Arc::clone(&held), &d.join("f"))
                .await
                .unwrap();
        writer.write_all(b"new").await.unwrap();
        let moved = root.path().join("moved");
        std::fs::rename(&d, &moved).unwrap();
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("f"), b"pre-existing").unwrap();
        writer
            .finalize(Some(0o640), Some((1_000_000, 0)), None, None, false)
            .await
            .unwrap();
        assert_eq!(std::fs::read(moved.join("f")).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(moved.join("f")).unwrap().mtime(),
            1_000_000
        );
        assert_eq!(std::fs::read(d.join("f")).unwrap(), b"pre-existing");
        assert_eq!(names(&moved), ["f"]);
        assert_eq!(names(&d), ["f"]);

        let mut discarded =
            StreamingAtomicWriter::create_exclusive_in(std::sync::Arc::clone(&held), &d.join("g"))
                .await
                .unwrap();
        discarded.write_all(b"gone").await.unwrap();
        let again = root.path().join("again");
        std::fs::rename(&moved, &again).unwrap();
        std::fs::create_dir(&moved).unwrap();
        discarded.discard().await;
        let dropped =
            StreamingAtomicWriter::create_exclusive_in(std::sync::Arc::clone(&held), &d.join("h"))
                .await
                .unwrap();
        drop(dropped);
        assert_eq!(names(&again), ["f"], "nothing left where it was made");
        assert!(names(&moved).is_empty());
        assert_eq!(names(&d), ["f"]);
    }

    /// Verification of 15a1e76d (#951), Major: on a CIFS/SMB mount Linux
    /// (5.5 and later) turns flock into a whole-file SMB lock, mandatory
    /// on Windows servers and most NAS shares, and the segmented engine's
    /// windows, which write through handles of their own, were refused
    /// (EACCES). SMB and CIFS take no locks, as NFS takes none.
    #[cfg(target_os = "linux")]
    #[test]
    fn smb_and_nfs_mounts_take_no_locks() {
        for (kind, usable) in [
            (0xFF53_4D42_u32, false),
            (0xFE53_4D42, false),
            (0x517B, false),
            (0x6969, false),
            (0xEF53, true),
            (0x0102_1994, true),
            (0x9123_683E, true),
        ] {
            assert_eq!(locks_usable_on(kind), usable, "{kind:#x}");
        }
    }

    /// Mutation of the final round of #951: the delta writer's claim took a
    /// temporary whose name had been taken over between its open and its lock
    /// for its own, and emptied another writer's file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_claim_on_a_replaced_temporary_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.bin.aerotmp");
        let other = dir.path().join("other");
        let replaced_then_locked = |_: &std::fs::File| {
            std::fs::write(&other, b"second").unwrap();
            std::fs::rename(&other, &temp).unwrap();
            Ok(())
        };
        assert_eq!(
            claim_temp_with(&temp, replaced_then_locked)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(std::fs::read(&temp).unwrap(), b"second");
    }

    /// A writer dropped without finalize ended its claim by the close alone,
    /// and a child another thread spawned meanwhile, which holds a copy of
    /// every descriptor until it execs, kept it held: the next writer of the
    /// file was refused as another download writing it. The copy kept open
    /// here is that child's.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_dropped_writers_temporary_is_taken_while_a_copy_of_its_descriptor_is_open() {
        use std::os::fd::AsFd;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("f.bin");
        let mut first = StreamingAtomicWriter::new(&target).await.unwrap();
        first.write_all(b"first").await.unwrap();
        first.flush().await.unwrap();
        let inherited = first.file.as_fd().try_clone_to_owned().unwrap();
        drop(first);
        let second = StreamingAtomicWriter::new(&target)
            .await
            .expect("the dropped writer's claim was still held");
        drop(second);
        drop(inherited);
    }

    /// The other side: tokio answers a write once a blocking thread has it,
    /// and that thread holds the file until the write is done. A writer
    /// dropped meanwhile keeps its claim until then; released at the drop, it
    /// let another writer take the temporary while the write still went into
    /// it. A FIFO nobody reads holds the write in flight for as long as needed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_writer_dropped_with_a_write_in_flight_keeps_its_claim_until_the_write_lands() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Opened to read too, so the open does not wait for a reader.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe)
            .unwrap();
        file.try_lock().unwrap();
        let mut writer = ClaimedFile {
            remove_on_drop: None,
            file: Some(tokio::fs::File::from_std(file)),
            locked: true,
        };
        // Far more than the pipe holds: the write blocks until it is read.
        let sent = writer.write(&vec![0u8; 1 << 20]).await.unwrap();
        drop(writer);
        let mut probe = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pipe)
            .unwrap();
        let held_while_writing = matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock));
        // Drained before any assertion: a write left blocked would hang the
        // runtime's shutdown instead of failing the test.
        let mut read = 0;
        let mut buf = vec![0u8; 64 * 1024];
        let mut released = false;
        for _ in 0..10_000 {
            if let Ok(n) = probe.read(&mut buf) {
                read += n;
            }
            if read >= sent && probe.try_lock().is_ok() {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            held_while_writing,
            "the claim ended while a write was still going into the file"
        );
        assert!(
            released,
            "the claim outlived the write ({read} of {sent} read)"
        );
    }
    use crate::aerorsync::engine_adapter::{apply_delta_streaming, EngineDeltaOp, MemoryBaseline};
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::AsyncWriteExt;

    fn fresh_tempdir() -> TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    /// Test 1: the writer's `AsyncWrite` impl is byte-identical to
    /// concatenating the chunks and writing them to the target path.
    #[tokio::test]
    async fn streaming_atomic_writer_round_trips() {
        let dir = fresh_tempdir();
        let target = dir.path().join("out.bin");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"hello ").await.expect("chunk1");
        w.write_all(b"streaming ").await.expect("chunk2");
        w.write_all(b"world").await.expect("chunk3");
        assert_eq!(w.bytes_written(), 21);
        let temp = w.temp_path().to_path_buf();
        w.finalize(None, None, None, None, false)
            .await
            .expect("finalize");

        let bytes = tokio::fs::read(&target).await.expect("read target");
        assert_eq!(bytes, b"hello streaming world");
        assert!(!temp.exists(), "rename must remove the temp file");
    }

    /// Test 2: pre-existing target with different bytes is overwritten
    /// by the rename cutover. The original bytes survive only until the
    /// rename completes; the test asserts the *post-finalize* state.
    #[tokio::test]
    async fn streaming_atomic_writer_overwrite_target() {
        let dir = fresh_tempdir();
        let target = dir.path().join("doc.txt");
        tokio::fs::write(&target, b"OLD BYTES")
            .await
            .expect("seed target");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"NEW PAYLOAD").await.expect("write");
        w.finalize(None, None, None, None, false)
            .await
            .expect("finalize");

        let bytes = tokio::fs::read(&target).await.expect("read");
        assert_eq!(bytes, b"NEW PAYLOAD");
    }

    /// Test 3: drop without finalize must leave the original target untouched
    /// and nothing else.
    #[tokio::test]
    async fn streaming_atomic_writer_dropped_keeps_target() {
        let dir = fresh_tempdir();
        let target = dir.path().join("important.bin");
        tokio::fs::write(&target, b"ORIGINAL_DO_NOT_LOSE")
            .await
            .expect("seed target");

        let temp = temp_path_for_streaming(&target);
        {
            let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
            w.write_all(b"PARTIAL_NEW_BYTES").await.expect("write");
            w.flush().await.expect("flush");
            assert!(temp.exists());
            // No finalize: drop the writer here.
        }

        let bytes = tokio::fs::read(&target).await.expect("read target");
        assert_eq!(
            bytes, b"ORIGINAL_DO_NOT_LOSE",
            "target must survive a drop without finalize"
        );
        assert!(!temp.exists(), "the temporary stayed behind");
    }

    /// Test 4: `finalize(Some(mode), Some(mtime))` reflects on the
    /// final inode. Unix-gated because Windows file mode bits are not
    /// faithful.
    #[cfg(unix)]
    #[tokio::test]
    async fn streaming_atomic_writer_preserves_mode_and_mtime() {
        use std::os::unix::fs::PermissionsExt;

        let dir = fresh_tempdir();
        let target = dir.path().join("perms.bin");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"data").await.expect("write");
        // Use a fixed historical timestamp so the assertion is exact.
        let mtime = (1_700_000_000_i64, 123_456_000_u32);
        w.finalize(Some(0o600), Some(mtime), None, None, false)
            .await
            .expect("finalize");

        let meta = tokio::fs::metadata(&target).await.expect("metadata");
        let mode_bits = meta.permissions().mode() & 0o777;
        assert_eq!(mode_bits, 0o600, "mode must be applied pre-rename");

        // Verify mtime: read it back through the same `filetime` crate
        // we used to set it, to avoid platform discrepancies.
        let ft = filetime::FileTime::from_last_modification_time(&meta);
        assert_eq!(ft.unix_seconds(), mtime.0, "mtime seconds must match");
        assert_eq!(ft.nanoseconds(), mtime.1, "mtime nanoseconds must match");
    }

    /// The streaming path takes the same peer-supplied `preserve_mode` that
    /// `write_atomic_chunked_core` does (see the `.finalize(preserve_mode, ..)`
    /// call in `delta_transport_impl`), so it needs the same guarantee: the
    /// setuid/setgid/sticky bits never survive onto the landed file. The
    /// sibling test above masks with 0o777 and so cannot see these bits;
    /// this one looks at all of 0o7777 on purpose.
    #[cfg(unix)]
    #[tokio::test]
    async fn streaming_atomic_writer_strips_peer_supplied_setuid_setgid_sticky() {
        use std::os::unix::fs::PermissionsExt;

        let dir = fresh_tempdir();

        for (peer_mode, expected) in [
            (0o4755_u32, 0o0755_u32), // setuid
            (0o2755, 0o0755),         // setgid
            (0o1755, 0o0755),         // sticky
            (0o7777, 0o0777),         // all three at once
            (0o0640, 0o0640),         // ordinary bits pass through untouched
        ] {
            let target = dir.path().join(format!("mode-{peer_mode:o}.bin"));
            let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
            w.write_all(b"data").await.expect("write");
            w.finalize(Some(peer_mode), None, None, None, false)
                .await
                .expect("finalize");

            let meta = tokio::fs::metadata(&target).await.expect("metadata");
            let actual = meta.permissions().mode() & 0o7777;
            assert_eq!(
                actual, expected,
                "peer-supplied mode {peer_mode:o} must land as {expected:o}, got {actual:o}"
            );
        }
    }

    /// Test 5: `bytes_written` accumulates accurately across N writes,
    /// including a zero-length write (poll_write may legitimately
    /// return Ready(Ok(0)) for empty buffers; the counter must not
    /// over-count).
    #[tokio::test]
    async fn streaming_atomic_writer_bytes_written_accumulates() {
        let dir = fresh_tempdir();
        let target = dir.path().join("counter.bin");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        assert_eq!(w.bytes_written(), 0);
        w.write_all(b"abcde").await.expect("w1");
        assert_eq!(w.bytes_written(), 5);
        w.write_all(b"").await.expect("w2-empty");
        assert_eq!(w.bytes_written(), 5);
        w.write_all(b"fghij").await.expect("w3");
        assert_eq!(w.bytes_written(), 10);
        w.finalize(None, None, None, None, false)
            .await
            .expect("finalize");

        let bytes = tokio::fs::read(&target).await.expect("read");
        assert_eq!(bytes, b"abcdefghij");
    }

    /// Test 6: defensive programming pin. `finalize` consumes `self`,
    /// so a "double finalize" is a compile-time impossibility. The test
    /// instead verifies (a) `committed()` returns `false` on a fresh
    /// writer and (b) the writer can be dropped without finalize and a
    /// fresh writer afterwards lands the target normally: i.e. the
    /// no-finalize path leaves no lingering state that would block a
    /// retry.
    #[tokio::test]
    async fn streaming_atomic_writer_double_finalize_errors() {
        let dir = fresh_tempdir();
        let target = dir.path().join("commit.bin");

        let w = StreamingAtomicWriter::new(&target).await.expect("new");
        assert!(!w.committed(), "fresh writer must not report committed");
        // Drop without finalize.
        drop(w);
        assert!(!target.exists(), "target was never written");

        // Build a fresh writer, finalize it, ensure the target lands.
        let w2 = StreamingAtomicWriter::new(&target).await.expect("new2");
        w2.finalize(None, None, None, None, false)
            .await
            .expect("finalize");
        assert!(target.exists(), "target landed after finalize");
    }

    /// Test 7: orphan `.aerotmp` from a previous (crashed) session is
    /// truncated by `new()` rather than failing: the idempotent
    /// recovery path that the cleanup CLI is the long-term solution
    /// for, but that the per-instance `new()` must not block on.
    #[tokio::test]
    async fn streaming_atomic_writer_temp_collision() {
        let dir = fresh_tempdir();
        let target = dir.path().join("contested.bin");
        let temp = temp_path_for_streaming(&target);

        // Pre-seed the temp with junk to simulate a crashed session.
        tokio::fs::write(&temp, b"STALE_JUNK_FROM_PRIOR_SESSION")
            .await
            .expect("seed temp");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"FRESH").await.expect("write");
        w.finalize(None, None, None, None, false)
            .await
            .expect("finalize");

        let bytes = tokio::fs::read(&target).await.expect("read");
        assert_eq!(
            bytes, b"FRESH",
            "stale temp must be truncated, not appended to"
        );
    }

    /// Integration pin: `apply_delta_streaming` (W2.2) drives the
    /// writer end-to-end. This is the production wiring W2.5 will land,
    /// minus the `download_inner` plumbing. Verifies that the producer
    /// + sink composition produces the expected reconstructed file.
    #[tokio::test]
    async fn apply_delta_streaming_into_writer_produces_expected_file() {
        let dir = fresh_tempdir();
        let target = dir.path().join("reconstructed.bin");

        let baseline_bytes: Vec<u8> = (0u8..=200u8).cycle().take(8 * 1024).collect();
        let mut baseline = MemoryBaseline::new(baseline_bytes.clone());
        let block_size: usize = 1024;

        // Mixed op stream: literal head + copy two blocks + literal tail.
        let head_lit: Vec<u8> = b"PROLOGUE-".to_vec();
        let tail_lit: Vec<u8> = b"-EPILOGUE".to_vec();
        let ops = vec![
            EngineDeltaOp::Literal(head_lit.clone()),
            EngineDeltaOp::CopyBlock(0),
            EngineDeltaOp::CopyBlock(2),
            EngineDeltaOp::Literal(tail_lit.clone()),
        ];

        let expected: Vec<u8> = head_lit
            .iter()
            .copied()
            .chain(baseline_bytes[0..block_size].iter().copied())
            .chain(
                baseline_bytes[2 * block_size..3 * block_size]
                    .iter()
                    .copied(),
            )
            .chain(tail_lit.iter().copied())
            .collect();

        let mut writer = StreamingAtomicWriter::new(&target).await.expect("new");
        let n = apply_delta_streaming(&mut baseline, ops, block_size, &mut writer)
            .await
            .expect("apply_delta_streaming");
        assert_eq!(n as usize, expected.len(), "byte count matches");
        assert_eq!(writer.bytes_written(), n);
        writer
            .finalize(None, None, None, None, false)
            .await
            .expect("finalize");

        let on_disk = tokio::fs::read(&target).await.expect("read target");
        assert_eq!(on_disk, expected);
    }

    /// Diagnostic helper: `temp_path_for_streaming` preserves the full
    /// extension chain (the deviation from the plan documented in the
    /// module docstring).
    #[test]
    fn temp_path_appends_suffix_preserves_extension() {
        let target = PathBuf::from("/tmp/data.tar.gz");
        let temp = temp_path_for_streaming(&target);
        assert_eq!(temp, PathBuf::from("/tmp/data.tar.gz.aerodelta.aerotmp"));

        let target_no_ext = PathBuf::from("/tmp/binary");
        let temp_no_ext = temp_path_for_streaming(&target_no_ext);
        assert_eq!(temp_no_ext, PathBuf::from("/tmp/binary.aerodelta.aerotmp"));
    }

    /// Smoke pin against any future buffering regression on
    /// `tokio::fs::File`: interleave writes with tokio yields and
    /// verify the final bytes are intact and ordered.
    #[tokio::test]
    async fn streaming_atomic_writer_survives_tokio_yields() {
        let dir = fresh_tempdir();
        let target = dir.path().join("yielded.bin");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        for i in 0..16u8 {
            w.write_all(&[i; 256]).await.expect("write");
            tokio::time::sleep(Duration::from_millis(0)).await;
        }
        w.finalize(None, None, None, None, false)
            .await
            .expect("finalize");

        let bytes = tokio::fs::read(&target).await.expect("read");
        assert_eq!(bytes.len(), 16 * 256);
        for (i, chunk) in bytes.chunks(256).enumerate() {
            assert!(
                chunk.iter().all(|b| *b == i as u8),
                "chunk {i} must be uniform"
            );
        }
    }

    /// R4: `apply_xattrs` runs on the temp file **before** the rename, so a
    /// kill-9 never exposes a target that is missing its metadata. Nothing on
    /// the success path can tell the two orders apart, since either way the
    /// final file ends up carrying the attributes. The failure path can: feed
    /// a blob that `apply_xattrs` rejects, and a target that exists afterwards
    /// can only mean the rename had already happened, which is precisely the
    /// block sitting in the wrong place.
    ///
    /// The rejection is `sanitize_xattrs_for_apply` refusing a name outside
    /// the `user.` namespace, which happens before any platform-specific code,
    /// so this pin holds on Windows as well as Unix.
    #[tokio::test]
    async fn xattr_apply_precedes_the_rename_so_a_rejection_leaves_no_target() {
        use crate::aerorsync::real_wire::XattrPair;

        let dir = fresh_tempdir();
        let target = dir.path().join("payload.bin");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"NEW PAYLOAD").await.expect("write");
        let temp = w.temp_path().to_path_buf();

        let poisoned = vec![XattrPair::inline("trusted.nope", b"v".to_vec())];
        let err = w
            .finalize(None, None, Some(poisoned), None, false)
            .await
            .expect_err("a rejected xattr blob must fail finalize");
        match err {
            WriteAtomicError::PostOpen { stage, .. } => assert_eq!(stage, "xattr"),
            other => panic!("expected PostOpen{{stage: \"xattr\"}}, got {other:?}"),
        }

        assert!(
            !target.exists(),
            "target exists after a rejected xattr apply: the rename ran first"
        );
        assert!(
            !temp.exists(),
            "temp must be cleaned up on the failure path"
        );
    }

    /// Same invariant seen from the other side: when the target already
    /// exists, a rejected xattr blob must leave the old bytes in place. If the
    /// apply moved after the rename, the cutover would have happened and the
    /// old content would be gone even though finalize reported a failure.
    #[tokio::test]
    async fn xattr_rejection_does_not_cut_over_an_existing_target() {
        use crate::aerorsync::real_wire::XattrPair;

        let dir = fresh_tempdir();
        let target = dir.path().join("doc.txt");
        tokio::fs::write(&target, b"OLD BYTES")
            .await
            .expect("seed target");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"NEW PAYLOAD").await.expect("write");

        let poisoned = vec![XattrPair::inline("trusted.nope", b"v".to_vec())];
        w.finalize(None, None, Some(poisoned), None, false)
            .await
            .expect_err("a rejected xattr blob must fail finalize");

        let bytes = tokio::fs::read(&target).await.expect("read target");
        assert_eq!(
            bytes, b"OLD BYTES",
            "the target was cut over despite the xattr rejection"
        );
    }

    #[tokio::test]
    async fn acl_apply_without_mode_fails_closed_and_leaves_target() {
        use crate::aerorsync::acl_fs::filesystem_acl_to_wire;
        use crate::aerorsync::real_wire::{AclNamedEntry, AclPrincipal, RsyncAcl};

        let dir = fresh_tempdir();
        let target = dir.path().join("doc.txt");
        tokio::fs::write(&target, b"OLD BYTES")
            .await
            .expect("seed target");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"NEW PAYLOAD").await.expect("write");
        let temp = w.temp_path().to_path_buf();
        let acls = filesystem_acl_to_wire(
            RsyncAcl {
                user_obj: Some(6),
                group_obj: Some(4),
                mask_obj: Some(4),
                other_obj: Some(4),
                names: vec![AclNamedEntry {
                    id: 65534,
                    principal: AclPrincipal::User,
                    access: 4,
                    name: None,
                }],
            },
            0o100_644,
        )
        .expect("wire");
        let err = w
            .finalize(None, None, None, Some(acls), true)
            .await
            .expect_err("ACL apply without a mode must fail closed");
        match err {
            WriteAtomicError::PostOpen { stage, source } => {
                assert_eq!(stage, "acl");
                let text = source.to_string();
                // The contract this test pins is the same on every platform:
                // fail closed at the `acl` stage, leave the target, remove the
                // temp. Only the REASON differs, so only the reason is gated.
                // On Unix the apply needs a file mode to rebuild the omitted
                // object bits and refuses without one; off Unix POSIX.1e ACLs
                // are never applied at all, so the writer refuses earlier and
                // names the platform. Asserting the Unix sentence everywhere
                // is what made this test fail on Windows for a reason that had
                // nothing to do with what it is about.
                if cfg!(unix) {
                    assert!(
                        text.contains("file mode"),
                        "error should name the missing mode, got {text}"
                    );
                } else {
                    assert!(
                        text.contains("ACL"),
                        "error should name the unsupported ACLs, got {text}"
                    );
                }
            }
            other => panic!("expected PostOpen{{stage: \"acl\"}}, got {other:?}"),
        }
        let bytes = tokio::fs::read(&target).await.expect("read target");
        assert_eq!(bytes, b"OLD BYTES");
        // G107: assert the STATE, not one name. `!temp.exists()` only covers
        // the temporary this test knows about, so a leftover written under any
        // other name stays invisible and the tempdir takes it away at drop.
        // The contract being pinned is "the directory holds the target and
        // nothing else", and that is what is checked.
        assert!(!temp.exists(), "temp must be cleaned up on ACL failure");
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read tempdir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "doc.txt")
            .collect();
        assert!(
            leftovers.is_empty(),
            "ACL failure must leave the target alone and nothing else behind, found {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn acl_hard_failure_leaves_existing_target_and_removes_temp() {
        use crate::aerorsync::real_wire::{AclWireEntry, FileListAcls};

        let dir = fresh_tempdir();
        let target = dir.path().join("doc.txt");
        tokio::fs::write(&target, b"OLD BYTES")
            .await
            .expect("seed target");

        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"NEW PAYLOAD").await.expect("write");
        let temp = w.temp_path().to_path_buf();
        let acls = FileListAcls {
            access: AclWireEntry::Reference(0),
            default: None,
        };
        let err = w
            .finalize(Some(0o644), None, None, Some(acls), true)
            .await
            .expect_err("unresolved ACL reference must fail finalize");
        match err {
            WriteAtomicError::PostOpen { stage, .. } => assert_eq!(stage, "acl"),
            other => panic!("expected PostOpen{{stage: \"acl\"}}, got {other:?}"),
        }
        let bytes = tokio::fs::read(&target).await.expect("read target");
        assert_eq!(bytes, b"OLD BYTES");
        assert!(!temp.exists(), "temp must be cleaned up on ACL failure");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn finalize_applies_chmod_then_acl_before_rename() {
        use crate::aerorsync::acl_fs::{
            apply_access_acl_fd, filesystem_acl_to_wire, read_access_acl_model_fd, AclApplyOutcome,
        };
        use crate::aerorsync::real_wire::{AclNamedEntry, AclPrincipal, RsyncAcl};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::io::AsRawFd;

        let dir = fresh_tempdir();
        let probe = tempfile::tempfile().expect("probe");
        let src = RsyncAcl {
            user_obj: Some(6),
            group_obj: Some(4),
            mask_obj: Some(4),
            other_obj: Some(0),
            names: vec![AclNamedEntry {
                id: 65534,
                principal: AclPrincipal::User,
                access: 4,
                name: None,
            }],
        };
        let acls = filesystem_acl_to_wire(src, 0o100_640).expect("wire");
        match apply_access_acl_fd(probe.as_raw_fd(), &acls, 0o100_640, true) {
            AclApplyOutcome::Applied => {}
            AclApplyOutcome::Unsupported { warning } => {
                eprintln!("skipping finalize ACL test: {warning}");
                return;
            }
            AclApplyOutcome::Failed { message } => {
                eprintln!("skipping finalize ACL test: {message}");
                return;
            }
        }

        let target = dir.path().join("payload.bin");
        let mut w = StreamingAtomicWriter::new(&target).await.expect("new");
        w.write_all(b"ACL DATA").await.expect("write");
        w.finalize(Some(0o640), None, None, Some(acls.clone()), true)
            .await
            .expect("finalize");

        let file = std::fs::File::open(&target).expect("open target");
        let mode = file.metadata().expect("meta").permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o640,
            "chmod then ACL with matching mask must keep 0640 through rename"
        );
        let reread = read_access_acl_model_fd(file.as_raw_fd()).expect("reread");
        assert_eq!(reread.mask_obj, Some(4));
        assert!(reread.names.iter().any(|n| n.id == 65534 && n.access == 4));
    }

    #[cfg(any(unix, windows))]
    fn temporary_link_fixture(target: &str, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("create temporary symlink fixture");
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(target, link).expect(
            "Windows regression tests require Developer Mode or the symlink creation privilege",
        );
    }

    /// A link at the temporary's name, left by a symlink download killed
    /// between making its link there and renaming it, points wherever the
    /// peer chose inside the download folder. The writer opened through it:
    /// on Linux the claim then refused the name (the lock was on the file the
    /// link points to) and the download fell back to the classic one; where
    /// no lock is taken it emptied that file (see
    /// `a_claim_that_takes_no_lock_never_empties_what_a_link_points_to`). The
    /// link is removed, never followed, and the writer takes the name.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_link_at_the_temporary_is_removed_and_what_it_points_to_is_kept() {
        let dir = fresh_tempdir();
        let target = dir.path().join("f.bin");
        let temp = temp_path_for_streaming(&target);
        let sibling = dir.path().join("sibling.bin");
        std::fs::write(&sibling, b"sibling content").unwrap();
        temporary_link_fixture("sibling.bin", &temp);

        let mut writer = StreamingAtomicWriter::new(&target)
            .await
            .expect("a link at the temporary's name refused the writer");
        assert!(std::fs::symlink_metadata(&temp).unwrap().is_file());
        writer.write_all(b"downloaded").await.unwrap();
        writer
            .finalize(None, None, None, None, false)
            .await
            .expect("finalize");
        assert_eq!(std::fs::read(&sibling).unwrap(), b"sibling content");
        assert!(std::fs::symlink_metadata(&target).unwrap().is_file());
        assert_eq!(std::fs::read(&target).unwrap(), b"downloaded");
    }

    /// The same link pointing at a name nothing holds: the open, which
    /// creates what it reaches, made a file there before the claim could
    /// refuse it.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_dangling_link_at_the_temporary_creates_nothing_where_it_points() {
        let dir = fresh_tempdir();
        let target = dir.path().join("f.bin");
        let temp = temp_path_for_streaming(&target);
        temporary_link_fixture("chosen-by-the-peer.bin", &temp);

        let opened = StreamingAtomicWriter::new(&target).await;
        assert_eq!(
            std::fs::symlink_metadata(dir.path().join("chosen-by-the-peer.bin"))
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::NotFound),
            "the open created the file the link points to"
        );
        let opened = opened.expect("a dangling link at the temporary's name refused the writer");
        assert!(std::fs::symlink_metadata(&temp).unwrap().is_file());
        drop(opened);
    }

    /// Where the claim takes no lock (outside Linux, on NFS and SMB mounts,
    /// and where the filesystem cannot lock, as here) nothing looked at what
    /// the open had reached before emptying it: the file the link points to.
    #[cfg(any(unix, windows))]
    #[test]
    fn a_claim_that_takes_no_lock_never_empties_what_a_link_points_to() {
        let dir = fresh_tempdir();
        let temp = dir.path().join("f.bin.aerotmp");
        let sibling = dir.path().join("sibling.bin");
        std::fs::write(&sibling, b"sibling content").unwrap();
        temporary_link_fixture("sibling.bin", &temp);
        let cannot_lock = |_: &std::fs::File| {
            Err(std::fs::TryLockError::Error(io::Error::from(
                io::ErrorKind::Unsupported,
            )))
        };

        let claimed = claim_temp_with(&temp, cannot_lock).expect("claim");
        assert_eq!(std::fs::read(&sibling).unwrap(), b"sibling content");
        assert!(std::fs::symlink_metadata(&temp).unwrap().is_file());
        drop(claimed);
    }

    /// A temporary nobody holds is removed for the symlink commit, which does
    /// not write it and would leave it behind. One a live writer holds is
    /// refused (`a_symlink_commit_is_refused_while_another_download_writes_the_file`,
    /// in `delta_transport_impl`).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stale_temporary_is_removed_for_a_writer_that_does_not_write_it() {
        let dir = fresh_tempdir();
        let temp = dir.path().join("f.lnk.aerotmp");
        std::fs::write(&temp, b"left by a killed download").unwrap();
        remove_temp_unless_live(&temp).expect("a stale temporary was refused");
        assert!(std::fs::symlink_metadata(&temp).is_err(), "it was kept");
        remove_temp_unless_live(&temp).expect("an absent temporary was refused");
    }

    /// A stale temporary whose removal fails stays at the name. Its lock
    /// ended with the close alone, and a copy of the descriptor (a child
    /// another thread spawned, until it execs; the duplicate kept here) kept
    /// it locked: the next writer of the file was refused as another download
    /// writing it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stale_temporary_that_cannot_be_removed_is_left_unlocked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_tempdir();
        let folder = dir.path().join("read-only");
        std::fs::create_dir(&folder).unwrap();
        let temp = folder.join("f.lnk.aerotmp");
        std::fs::write(&temp, b"left by a killed download").unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = |folder: &Path| {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap()
        };
        // A folder without write permission still takes a removal from root:
        // nothing to check there.
        if std::fs::write(folder.join("probe"), b"").is_ok() {
            eprintln!("skipping: this user removes files from a read-only folder");
            writable(&folder);
            return;
        }
        let inherited = std::cell::RefCell::new(None);
        let lock_and_copy = |file: &std::fs::File| {
            *inherited.borrow_mut() = Some(file.try_clone().unwrap());
            file.try_lock()
        };

        let kept = remove_temp_unless_live_with(&temp, lock_and_copy);
        let probe = std::fs::OpenOptions::new().write(true).open(&temp).unwrap();
        let free = probe.try_lock().is_ok();
        drop(inherited);
        writable(&folder);
        assert_eq!(
            kept.err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(
            free,
            "the kept temporary stayed locked while a copy of its descriptor was open"
        );
    }

    /// Where the claim takes no lock nothing tells a live temporary from a
    /// stale one: removed by name, a live one went from under its writer.
    #[cfg(unix)]
    #[test]
    fn a_temporary_that_cannot_be_locked_is_left_alone() {
        let dir = fresh_tempdir();
        let temp = dir.path().join("f.lnk.aerotmp");
        std::fs::write(&temp, b"maybe a live download").unwrap();
        let cannot_lock = |_: &std::fs::File| {
            Err(std::fs::TryLockError::Error(io::Error::from(
                io::ErrorKind::Unsupported,
            )))
        };
        remove_temp_unless_live_with(&temp, cannot_lock).expect("refused");
        assert_eq!(std::fs::read(&temp).unwrap(), b"maybe a live download");
    }

    /// A link left at the temporary's name is removed as a link: the file it
    /// points to stays as it was.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_temporary_is_removed_as_a_link_for_a_writer_that_does_not_write_it() {
        let dir = fresh_tempdir();
        let temp = dir.path().join("f.lnk.aerotmp");
        let sibling = dir.path().join("sibling.bin");
        std::fs::write(&sibling, b"sibling content").unwrap();
        std::os::unix::fs::symlink("sibling.bin", &temp).unwrap();
        remove_temp_unless_live(&temp).expect("a leftover link was refused");
        assert!(
            std::fs::symlink_metadata(&temp).is_err(),
            "the link was kept"
        );
        assert_eq!(std::fs::read(&sibling).unwrap(), b"sibling content");
    }

    /// What the name holds when a leftover link is removed is looked at
    /// again: a regular file there now is the temporary another writer made
    /// after removing the same leftover, and is kept.
    #[cfg(unix)]
    #[test]
    fn a_leftover_link_replaced_before_its_removal_is_kept() {
        let dir = fresh_tempdir();
        let temp = dir.path().join("f.bin.aerotmp");
        std::fs::write(&temp, b"the other writer").unwrap();
        remove_leftover_link(&temp).unwrap();
        assert_eq!(std::fs::read(&temp).unwrap(), b"the other writer");
    }

    /// CodeRabbit on #1290: two writers that found the same leftover link both
    /// removed it by name, and the one that looked first could remove the live
    /// temporary the other had made there meanwhile. The other writer here
    /// starts between the first one's look and its removal, and is given the
    /// time to remove the link and make its temporary: it waits for the
    /// folder lock instead.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_leftover_link_is_removed_while_no_other_writer_can_replace_it() {
        let dir = fresh_tempdir();
        let temp = dir.path().join("f.bin.aerotmp");
        std::os::unix::fs::symlink("sibling.bin", &temp).unwrap();
        let mut other = None;
        remove_leftover_link_with(&temp, || {
            let temp = temp.clone();
            other = Some(std::thread::spawn(move || {
                remove_leftover_link(&temp).unwrap();
                std::fs::write(&temp, b"the other writer").unwrap();
            }));
            std::thread::sleep(Duration::from_millis(200));
        })
        .unwrap();
        other.unwrap().join().unwrap();
        assert_eq!(
            std::fs::read(&temp).map_err(|e| e.kind()),
            Ok(b"the other writer".to_vec()),
            "the other writer's temporary was removed"
        );
    }

    /// CodeRabbit on #1290: a folder this process may write but not read
    /// cannot be opened, and that made the folder lock an error: a leftover
    /// link there refused every claim of the file and every symlink commit
    /// of it, for as long as it stayed. Such a folder is one whose lock
    /// cannot be taken, and the link is removed without it, as the claim
    /// goes on without a lock it cannot take.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_leftover_link_in_a_folder_that_cannot_be_opened_is_still_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_tempdir();
        let folder = dir.path().join("write-only");
        std::fs::create_dir(&folder).unwrap();
        let sibling = folder.join("sibling.bin");
        std::fs::write(&sibling, b"the sibling").unwrap();
        let claimed = folder.join("f.bin.aerotmp");
        let committed = folder.join("g.bin.aerotmp");
        std::os::unix::fs::symlink("sibling.bin", &claimed).unwrap();
        std::os::unix::fs::symlink("sibling.bin", &committed).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300)).unwrap();
        let readable = |folder: &Path| {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap()
        };
        // Root opens a folder it cannot read: nothing to check there.
        if std::fs::File::open(&folder).is_ok() {
            eprintln!("skipping: this user opens a folder it cannot read");
            readable(&folder);
            return;
        }

        let claim = claim_temp(&claimed);
        let removed = remove_temp_unless_live(&committed);
        readable(&folder);
        assert_eq!(claim.as_ref().map(drop).map_err(|e| e.kind()), Ok(()));
        assert!(
            std::fs::symlink_metadata(&claimed).is_ok_and(|found| found.is_file()),
            "the claim did not make its temporary in place of the link"
        );
        assert_eq!(removed.map_err(|e| e.kind()), Ok(()));
        assert_eq!(
            std::fs::symlink_metadata(&committed)
                .map(|_| ())
                .map_err(|e| e.kind()),
            Err(io::ErrorKind::NotFound),
            "the leftover link was kept"
        );
        assert_eq!(std::fs::read(&sibling).unwrap(), b"the sibling");
    }

    /// CodeRabbit on #1290: a writer killed between giving its temporary the
    /// peer's mode and the rename leaves it read-only, and the lock was taken
    /// through a writable open: refused, and every symlink commit of the file
    /// failed on it until it was removed by hand.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_only_stale_temporary_is_removed_for_a_writer_that_does_not_write_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_tempdir();
        let temp = dir.path().join("f.lnk.aerotmp");
        std::fs::write(&temp, b"left by a killed download").unwrap();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o444)).unwrap();
        remove_temp_unless_live(&temp).expect("a read-only stale temporary was refused");
        assert!(std::fs::symlink_metadata(&temp).is_err(), "it was kept");
    }

    #[tokio::test]
    async fn temp_path_for_is_unique_per_invocation() {
        // U-14 regression pin: two calls with the same target produce
        // distinct temp paths so concurrent writers do not race.
        let target = Path::new("/tmp/does-not-exist.bin");
        let a = temp_path_for(target);
        let b = temp_path_for(target);
        assert_ne!(a, b, "concurrent writers must get distinct temp paths");
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A handle on `path`, for the writers of
    /// [`StreamingAtomicWriter::create_exclusive_in`].
    fn held(path: &Path) -> std::sync::Arc<cap_std::fs::Dir> {
        std::sync::Arc::new(
            cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority()).unwrap(),
        )
    }

    /// CodeRabbit on #1648 (review 6422015136, walkthrough, resilience):
    /// a cancelled tree download drops its writer without running any
    /// cleanup code, and the in-flight temporary stayed behind. A writer
    /// of [`StreamingAtomicWriter::create_exclusive_in`] removes it when
    /// dropped, and a finalized one leaves the target and nothing else.
    #[tokio::test]
    async fn an_exclusive_temporary_is_removed_when_its_writer_is_dropped() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.bin");

        let mut writer = StreamingAtomicWriter::create_exclusive_in(held(dir.path()), &target)
            .await
            .unwrap();
        writer.write_all(b"half a file").await.unwrap();
        assert!(writer.temp_path().exists());
        drop(writer);
        assert!(
            names_in(dir.path()).is_empty(),
            "{:?}",
            names_in(dir.path())
        );

        let mut writer = StreamingAtomicWriter::create_exclusive_in(held(dir.path()), &target)
            .await
            .unwrap();
        writer.write_all(b"a whole file").await.unwrap();
        writer
            .finalize(None, None, None, None, false)
            .await
            .unwrap();
        assert_eq!(names_in(dir.path()), ["a.bin"]);
        assert_eq!(std::fs::read(&target).unwrap(), b"a whole file");
    }

    /// The same for the one temporary of a single download, also when the
    /// download is dropped while the blocking task that claims it is out. The
    /// part another download of the file left is never touched.
    #[tokio::test]
    async fn a_dropped_writer_removes_its_temporary_and_no_other_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.bin");
        let part = temp_sibling(&target, TEMP_SUFFIX);
        std::fs::write(&part, b"first part").unwrap();

        let mut writer = StreamingAtomicWriter::new(&target).await.unwrap();
        writer.write_all(b"half a file").await.unwrap();
        assert_eq!(names_in(dir.path()).len(), 2);
        drop(writer);
        assert_eq!(names_in(dir.path()), ["a.bin.aerotmp"]);

        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        CREATED_HOOKS.lock().unwrap().push((
            temp_path_for_streaming(&target),
            Box::new(move || {
                let _ = reached_tx.send(());
                let _ = go_rx.recv();
            }),
        ));
        let at = target.clone();
        let task = tokio::spawn(async move { StreamingAtomicWriter::new(&at).await });
        tokio::task::spawn_blocking(move || reached_rx.recv().unwrap())
            .await
            .unwrap();
        task.abort();
        assert!(matches!(task.await, Err(e) if e.is_cancelled()));
        assert_eq!(names_in(dir.path()).len(), 2, "the temporary exists");
        go_tx.send(()).unwrap();
        for _ in 0..500 {
            if names_in(dir.path()).len() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(names_in(dir.path()), ["a.bin.aerotmp"]);
        assert_eq!(std::fs::read(&part).unwrap(), b"first part");
    }

    /// Independent review of round 8 (c2): the temporary was owned by its
    /// guard only once the writer was built, so a cancel while the
    /// blocking task that creates it was out left the name behind; and a
    /// discard removed the name, then the guard removed it again. The guard
    /// owns the file from `create_new` on, and a discard removes it once.
    #[tokio::test]
    async fn an_exclusive_temporary_has_one_owner_from_its_creation() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.bin");
        std::fs::write(&target, b"the committed file").unwrap();

        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        CREATED_HOOKS.lock().unwrap().push((
            target.clone(),
            Box::new(move || {
                let _ = reached_tx.send(());
                let _ = go_rx.recv();
            }),
        ));
        let at = target.clone();
        let in_dir = held(dir.path());
        let task =
            tokio::spawn(
                async move { StreamingAtomicWriter::create_exclusive_in(in_dir, &at).await },
            );
        tokio::task::spawn_blocking(move || reached_rx.recv().unwrap())
            .await
            .unwrap();
        assert_eq!(names_in(dir.path()).len(), 2, "the temporary exists");
        task.abort();
        assert!(matches!(task.await, Err(e) if e.is_cancelled()));
        go_tx.send(()).unwrap();
        let mut gone = false;
        for _ in 0..500 {
            if names_in(dir.path()) == ["a.bin"] {
                gone = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            gone,
            "the abandoned temporary is removed: {:?}",
            names_in(dir.path())
        );

        let writer = StreamingAtomicWriter::create_exclusive_in(held(dir.path()), &target)
            .await
            .unwrap();
        let temp = writer.temp_path().to_path_buf();
        crate::aerorsync::delta_transport_impl::discard_streaming_temp(writer).await;
        let removals = GUARD_REMOVALS
            .lock()
            .unwrap()
            .iter()
            .filter(|p| **p == temp)
            .count();
        assert_eq!(removals, 1, "one removal, by the guard");
        assert_eq!(names_in(dir.path()), ["a.bin"]);
        assert_eq!(std::fs::read(&target).unwrap(), b"the committed file");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_temporaries_are_created_and_reused_as_0600_before_finalize() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        // Ensure the temp directory itself stays writable even when the test
        // process runs under an owner-masking umask (e.g. 0277).
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = dir.path().join("secret.bin");

        // Fresh StreamingAtomicWriter::new creates its temp with mode 0600.
        let mut w = StreamingAtomicWriter::new(&target).await.unwrap();
        let fresh_mode = std::fs::metadata(w.temp_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(fresh_mode, 0o600, "fresh temp must be 0600 before writing");
        w.write_all(b"secret").await.unwrap();
        w.finalize(Some(0o640), None, None, None, false)
            .await
            .unwrap();
        let final_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(final_mode, 0o640, "finalize must restore requested mode");

        // A pre-existing leftover temporary with wide permissions (0644) is
        // tightened to 0600 on claim before truncation or writing.
        let temp = temp_path_for_streaming(&target);
        std::fs::write(&temp, b"stale").unwrap();
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o644)).unwrap();
        let w2 = StreamingAtomicWriter::new(&target).await.unwrap();
        let reused_mode = std::fs::metadata(&temp).unwrap().permissions().mode() & 0o777;
        assert_eq!(reused_mode, 0o600, "reused temp must be tightened to 0600");
        drop(w2);
        let _ = std::fs::remove_file(&temp);

        // Exclusive tree-download temporaries are created as 0600 as well.
        let w3 = StreamingAtomicWriter::create_exclusive_in(held(dir.path()), &target)
            .await
            .unwrap();
        let excl_mode = std::fs::metadata(w3.temp_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(excl_mode, 0o600, "exclusive temp must be 0600");
        drop(w3);

        // Streaming finalize(None, ...) intentionally keeps 0600 on Unix.
        let target_no_mode = dir.path().join("stream_private.bin");
        let mut w_priv = StreamingAtomicWriter::new(&target_no_mode).await.unwrap();
        w_priv.write_all(b"private-stream").await.unwrap();
        w_priv
            .finalize(None, None, None, None, false)
            .await
            .unwrap();
        let stream_no_mode = std::fs::metadata(&target_no_mode)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            stream_no_mode, 0o600,
            "streaming finalize(None, ...) must keep declared 0600 mode"
        );

        // Bulk write_atomic_chunked path: with preserve_mode = None the
        // published file intentionally keeps the temporary's 0600 mode, and
        // with preserve_mode = Some(0640) the final file gets 0640.
        let bulk_no_mode = dir.path().join("bulk_private.bin");
        write_atomic_chunked(&bulk_no_mode, b"private", 4096, None, None, None)
            .await
            .unwrap();
        let bulk_temp_mode = std::fs::metadata(&bulk_no_mode)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            bulk_temp_mode, 0o600,
            "bulk write temp must be created with 0600"
        );

        let bulk_with_mode = dir.path().join("bulk_0640.bin");
        write_atomic_chunked(&bulk_with_mode, b"shared", 4096, None, Some(0o640), None)
            .await
            .unwrap();
        let bulk_final_mode = std::fs::metadata(&bulk_with_mode)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            bulk_final_mode, 0o640,
            "bulk write must apply requested final mode 0640"
        );
    }
}
