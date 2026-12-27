//! Telling an open file from another one put at its path.
//!
//! The file number (device and inode, or volume and file index) says it, but
//! some disks give a file a new number by themselves: a CIFS mount with
//! `noserverino` makes one up each time the kernel forgets the file, and a
//! remount can change the device of any network or btrfs folder. There the
//! change time decides. No program can set it, so a file with the change time
//! of the one seen before is that file, with its bytes.
//!
//! That holds only where the disk keeps a change time of its own. FAT, exFAT
//! and most FUSE mounts (sshfs, rclone) copy the modification time into it,
//! which any program can set, so on a disk not known to keep one the number
//! must match, as it always had to.
//!
//! AeroCloud's `LocalFileState` is meant to be more lenient about the number:
//! an error there costs a conflict copy, here it would join the parts of two
//! files into one.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A file changed this short a time before it was marked can be replaced
/// within the same tick of the disk's clock, and the two then share their
/// change time.
const CLOCK_TICK: Duration = Duration::from_millis(100);

/// What a later open of the same path is compared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMark {
    id: (u64, u64),
    /// Kept only when it was past [`CLOCK_TICK`].
    changed: Option<i128>,
}

impl FileMark {
    /// The mark of a file with these facts, read from it just now.
    pub fn new(id: (u64, u64), changed: Option<i128>) -> Self {
        let settled = SystemTime::now()
            .checked_sub(CLOCK_TICK)
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .and_then(|at| i128::try_from(at.as_nanos()).ok());
        Self {
            id,
            changed: changed.filter(|changed| settled.is_some_and(|at| *changed <= at)),
        }
    }

    /// Durable records also travel across mounts with one-second clocks.
    pub(crate) fn settled_for_resume(changed: Option<i128>) -> bool {
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(1))
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        changed.is_some_and(|ns| ns > 0 && cutoff.is_some_and(|at| ns <= at.as_nanos() as i128))
    }

    pub fn id(&self) -> (u64, u64) {
        self.id
    }

    /// Whether the file now open at `path` is the marked one, unreplaced.
    pub fn is_still(&self, now: &Self, path: &Path) -> bool {
        self.id == now.id || only_renumbered(path, self.changed, now.changed)
    }

    /// The same file under the number a disk may give it next.
    #[cfg(test)]
    pub fn renumbered(self) -> Self {
        Self {
            id: (self.id.0, self.id.1 ^ 1),
            ..self
        }
    }
}

/// [`FileMark`] of an open file; `None` where the system numbers no files.
pub async fn open_file_mark(file: &tokio::fs::File) -> std::io::Result<Option<FileMark>> {
    let id = super::open_file_id(file).await?;
    #[cfg(unix)]
    let changed = super::checkpoint::change_time(&file.metadata().await?);
    #[cfg(not(unix))]
    let changed = None;
    Ok(id.map(|id| FileMark::new(id, changed)))
}

/// Whether two numbers read at `path` can be of one file, because its change
/// time did not move and this disk keeps one of its own.
pub fn only_renumbered(path: &Path, before: Option<i128>, now: Option<i128>) -> bool {
    // A server that keeps none answers with the start of some epoch.
    before.is_some_and(|before| before > 0) && before == now && keeps_change_time(path)
}

/// Whether the disk under `path` is one known to keep a real change time.
#[cfg(target_os = "linux")]
fn keeps_change_time(path: &Path) -> bool {
    // The type is 32 bits wide, sign-extended on some platforms.
    rustix::fs::statfs(path).is_ok_and(|stat| kind_keeps_change_time(stat.f_type as u32))
}

/// `f_type` values, from linux/magic.h and the sources of each file system.
#[cfg(target_os = "linux")]
fn kind_keeps_change_time(kind: u32) -> bool {
    matches!(
        kind,
        0xEF53            // ext2, ext3, ext4
            | 0x5846_5342 // XFS
            | 0x9123_683E // btrfs
            | 0xF2F5_2010 // F2FS
            | 0x2FC1_2FC1 // ZFS
            | 0xCA45_1A4E // bcachefs
            | 0x0102_1994 // tmpfs
            | 0x794C_7630 // overlayfs
            | 0x6969      // NFS
            | 0xFF53_4D42 // CIFS, SMB1
            | 0xFE53_4D42 // CIFS, SMB2 and later
    )
}

#[cfg(target_os = "macos")]
fn keeps_change_time(path: &Path) -> bool {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is NUL-terminated and alive for the call, and `stat` is a
    // valid buffer for one `statfs`.
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: the call above succeeded, so it filled the structure.
    let stat = unsafe { stat.assume_init() };
    // SAFETY: the kernel ends this fixed array with a NUL, and it lives as
    // long as `stat`.
    let kind = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) };
    matches!(kind.to_bytes(), b"apfs" | b"hfs" | b"nfs" | b"smbfs")
}

/// Windows keeps the number of a file; elsewhere nothing is known.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn keeps_change_time(_path: &Path) -> bool {
    false
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    /// Another number is the same file only with the same change time, one
    /// old enough to tell two files apart, on a disk that keeps it.
    #[test]
    fn a_new_number_alone_is_the_same_file_only_where_the_change_time_proves_it() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            keeps_change_time(dir.path()),
            "setup: the temporary folder is on a disk without a change time"
        );
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let now = now.as_nanos() as i128;
        assert!(!FileMark::settled_for_resume(Some(now)));
        assert!(!FileMark::settled_for_resume(Some(now - 500_000_000)));
        assert!(FileMark::settled_for_resume(Some(now - 2_000_000_000)));
        let old = Some(now - 1_000_000_000);
        let nowhere = dir.path().join("missing").join("file");
        for (case, before, after, path, same) in [
            ("renumbered", old, old, dir.path(), true),
            (
                "changed since",
                old,
                Some(now - 500_000_000),
                dir.path(),
                false,
            ),
            ("no change time", None, None, dir.path(), false),
            (
                "the start of the epoch",
                Some(0),
                Some(0),
                dir.path(),
                false,
            ),
            (
                "changed in this tick",
                Some(now),
                Some(now),
                dir.path(),
                false,
            ),
            ("disk not known", old, old, nowhere.as_path(), false),
        ] {
            let marked = FileMark::new((1, 1), before);
            let again = FileMark::new((1, 2), after);
            assert_eq!(marked.is_still(&again, path), same, "{case}");
            assert!(marked.is_still(&marked, path), "{case}: same number");
        }
    }

    /// The disks that copy the modification time into the change time are not
    /// trusted with it, nor is one that is not known.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_disks_with_a_change_time_of_their_own_are_trusted() {
        for (disk, kind, trusted) in [
            ("ext4", 0xEF53, true),
            ("CIFS", 0xFF53_4D42, true),
            ("SMB2", 0xFE53_4D42, true),
            ("FUSE", 0x6573_5546, false),
            ("FAT", 0x4D44, false),
            ("exFAT", 0x2011_BAB0, false),
            ("unknown", 0x1234_5678, false),
        ] {
            assert_eq!(kind_keeps_change_time(kind), trusted, "{disk}");
        }
    }
}
