// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Whether two looks were at the same file, by one rule for every caller.
//!
//! - The same number is the same file, while one of the two is held open: a
//!   number is not given again while its file is in use.
//! - Another number is another file only on a disk known to keep the number of
//!   a file ([`keeps_numbers`]). FAT, exFAT, network and FUSE disks make one
//!   up, and may give the same file another one when it comes back into memory.
//! - A held file that no name leads to any more was removed, on any disk.
//! - Everything else is unknown (`None`), and each caller takes the side that
//!   loses nothing: it compares size and date, refuses no work, and removes
//!   nothing it is not sure of.

use crate::transfer_dag::checkpoint::held_file_id;
use std::fs::{File, Metadata};
use std::path::Path;

/// Whether `path` names the open file `file`, a regular one; `None` where
/// nobody can say.
pub(crate) fn path_names(path: &Path, file: &File) -> std::io::Result<Option<bool>> {
    let mut options = File::options();
    options.read(true);
    // A pipe put there meanwhile would be waited for until someone writes it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let named = match options.open(path) {
        Ok(named) => named,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some(false)),
        // Removed, and named until its last handle closes: `file` was just
        // opened there, so nothing else refuses this.
        Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(Some(false))
        }
        Err(e) => return Err(e),
    };
    if !named.metadata()?.is_file() {
        return Ok(Some(false));
    }
    if number_of(&named)
        .zip(number_of(file))
        .is_some_and(|(named, held)| named == held)
    {
        return Ok(Some(true));
    }
    // A disk can say of every file that it has no name (FUSE passes on what its
    // program answers): believed only if the file just found by name has one.
    let removed = has_no_name(file) && !has_no_name(&named);
    let another = removed || keeps_numbers_of(file);
    Ok(another.then_some(false))
}

/// The number of the file `meta` was read from at `path`, or `None` on a disk
/// that may give the same file another one, and on Windows, whose metadata has
/// none (the creation time tells two files apart there).
pub(crate) fn kept_number(path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // A link is on the disk of its folder, not on the one it leads to.
        let on = match path.parent() {
            Some(folder) if meta.is_symlink() => folder,
            _ => path,
        };
        keeps_numbers(on).then(|| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, meta);
        None
    }
}

/// What tells the open file from the others of its volume, if anything.
fn number_of(file: &File) -> Option<(u64, u64)> {
    #[cfg(test)]
    {
        static LOOKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if NO_FILE_ID_HERE.get() {
            return None;
        }
        if NEW_FILE_ID_HERE.get() {
            let look = LOOKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Some((u64::MAX, look));
        }
    }
    held_file_id(file)
}

/// Whether the open file was removed from every name it had. A disk that keeps
/// a removed file under a hidden name (NFS, FUSE) does not say so.
fn has_no_name(file: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        file.metadata().is_ok_and(|meta| meta.nlink() == 0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `file` is an open handle for the whole call, and `info` is a
        // writable structure of the type the call fills.
        let read = unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) };
        read.is_ok() && info.nNumberOfLinks == 0
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        false
    }
}

/// Whether the disk `file` is on keeps the number of a file.
fn keeps_numbers_of(file: &File) -> bool {
    #[cfg(test)]
    if NO_FILE_ID_HERE.get() || NEW_FILE_ID_HERE.get() {
        return false;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        rustix::fs::fstatfs(file).is_ok_and(|stat| disk_keeps_numbers(&stat))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
        let mut name = [0u16; 32];
        // SAFETY: `file` is an open handle for the whole call, and `name` is a
        // writable buffer whose length the call is given.
        let read = unsafe {
            GetVolumeInformationByHandleW(
                HANDLE(file.as_raw_handle()),
                None,
                None,
                None,
                None,
                Some(&mut name),
            )
        };
        let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        read.is_ok()
            && !is_on_the_network(file)
            && matches!(
                String::from_utf16_lossy(&name[..end]).as_str(),
                "NTFS" | "ReFS"
            )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = file;
        false
    }
}

/// Whether the open file is reached over the network, or nobody can say. The
/// name of its disk does not tell: a server gives the one it likes, and Samba
/// says NTFS.
#[cfg(windows)]
fn is_on_the_network(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, VOLUME_NAME_NT};
    // Every network client of Windows has its files under this device.
    const NETWORK: &str = r"\Device\Mup\";
    // The longest path Windows has.
    let mut path = vec![0u16; 32 * 1024];
    // SAFETY: `file` is an open handle for the whole call, and `path` is a
    // writable buffer whose length the call is given.
    let length = unsafe {
        GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut path, VOLUME_NAME_NT)
    } as usize;
    match path.get(..length) {
        None | Some([]) => true,
        Some(path) => String::from_utf16_lossy(path).starts_with(NETWORK),
    }
}

/// [`keeps_numbers_of`] for what is at `path`.
#[cfg(unix)]
fn keeps_numbers(path: &Path) -> bool {
    #[cfg(test)]
    if NO_FILE_ID_HERE.get() || NEW_FILE_ID_HERE.get() {
        return false;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        rustix::fs::statfs(path).is_ok_and(|stat| disk_keeps_numbers(&stat))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        false
    }
}

/// The local disks that store the number of a file with it. One that is not
/// listed is taken for one that makes it up: a file read as replaced at every
/// look would never settle, a replaced one still shows by its size and dates.
#[cfg(target_os = "linux")]
fn disk_keeps_numbers(stat: &rustix::fs::StatFs) -> bool {
    // A filesystem magic is 32 bits, whatever the width of `f_type`.
    matches!(
        stat.f_type as u32,
        0xEF53            // ext2, ext3, ext4
            | 0x5846_5342 // XFS
            | 0x9123_683E // Btrfs
            | 0xF2F5_2010 // F2FS
            | 0x2FC1_2FC1 // ZFS
            | 0xCA45_1A4E // bcachefs
            | 0x3153_464A // JFS
            | 0x7366_746E // NTFS, the kernel's driver
            | 0xF15F      // eCryptfs, those of the disk under it
            | 0x0102_1994 // tmpfs, whose files stay in memory
    )
}

#[cfg(target_os = "macos")]
fn disk_keeps_numbers(stat: &rustix::fs::StatFs) -> bool {
    let name: Vec<u8> = stat
        .f_fstypename
        .iter()
        .map(|c| *c as u8)
        .take_while(|c| *c != 0)
        .collect();
    matches!(name.as_slice(), b"apfs" | b"hfs")
}

#[cfg(test)]
type VolumeFlag = std::thread::LocalKey<std::cell::Cell<bool>>;

#[cfg(test)]
thread_local! {
    /// The volume of this test thread does not identify its files.
    pub(crate) static NO_FILE_ID_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// It gives a file another number at every look.
    pub(crate) static NEW_FILE_ID_HERE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// The volume of this test thread is what the flag says, until this is dropped.
#[cfg(test)]
pub(crate) struct VolumeIs(&'static VolumeFlag);

#[cfg(test)]
impl VolumeIs {
    pub(crate) fn new(flag: &'static VolumeFlag) -> Self {
        flag.set(true);
        Self(flag)
    }
}

#[cfg(test)]
impl Drop for VolumeIs {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file held open, and what its path names once it was moved away, with
    /// another put there or not.
    #[test]
    fn another_number_is_another_file_only_where_the_disk_keeps_it() {
        for (case, volume, itself) in [
            ("the disk of this test", None, Some(true)),
            ("no numbers", Some(&NO_FILE_ID_HERE), None),
            ("made up numbers", Some(&NEW_FILE_ID_HERE), None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("record");
            std::fs::write(&path, "held").unwrap();
            let held = File::open(&path).unwrap();
            let _volume = volume.map(VolumeIs::new);
            let moved = keeps_numbers_of(&held).then_some(false);
            let names = || path_names(&path, &held).unwrap();
            assert_eq!(names(), itself, "{case}: itself");
            std::fs::rename(&path, dir.path().join("moved")).unwrap();
            assert_eq!(names(), Some(false), "{case}: nothing there");
            std::fs::write(&path, "another").unwrap();
            assert_eq!(names(), moved, "{case}: another file");
        }
    }

    /// CodeRabbit 5052569099 on #1789: the tests here run on any disk, listed
    /// or not. The list itself is told which one it is.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_listed_disk_keeps_the_numbers() {
        let mut stat = rustix::fs::statfs("/").unwrap();
        for (disk, kind, keeps) in [
            ("ext4", 0xEF53_u32, true),
            ("Btrfs", 0x9123_683E, true),
            ("tmpfs", 0x0102_1994, true),
            ("FAT", 0x4D44, false),
            ("exFAT", 0x2011_BAB0, false),
            ("overlayfs", 0x794C_7630, false),
            ("NFS", 0x6969, false),
            ("FUSE", 0x6573_5546, false),
        ] {
            stat.f_type = kind as _;
            assert_eq!(disk_keeps_numbers(&stat), keeps, "{disk}");
        }
    }

    /// CodeRabbit 5052569093 on #1789: a pipe put at the name of a temporary
    /// held a cancelled download, and one about to publish, for ever.
    #[cfg(unix)]
    #[test]
    fn a_pipe_is_not_the_file_and_is_not_waited_for() {
        use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "held").unwrap();
        let held = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a string that ends with a zero, alive for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| tell.send(path_names(&path, &held).unwrap()).unwrap());
            let named = told.recv_timeout(std::time::Duration::from_secs(5)).ok();
            if named.is_none() {
                // Someone to write it lets the look that waits go.
                let mut writer = File::options();
                writer.write(true).custom_flags(libc::O_NONBLOCK);
                let _ = writer.open(&path);
            }
            assert_eq!(named, Some(Some(false)), "None: it waits for the pipe");
        });
    }

    /// CodeRabbit 5051091377 on #1789: a removed file is no path's file, also
    /// where the numbers say nothing and another file has its name by now.
    #[cfg(unix)]
    #[test]
    fn a_removed_file_is_not_the_one_its_path_names_on_any_disk() {
        for volume in [&NO_FILE_ID_HERE, &NEW_FILE_ID_HERE] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("record");
            std::fs::write(&path, "held").unwrap();
            let held = File::open(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, "another").unwrap();
            let _volume = VolumeIs::new(volume);
            assert_eq!(path_names(&path, &held).unwrap(), Some(false));
        }
    }

    /// A disk that says of every file that it has no name says nothing about
    /// one. A removed file opened again through its handle is such a file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_disk_where_no_file_has_a_name_removes_none() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "held").unwrap();
        let held = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let again = format!("/proc/self/fd/{}", held.as_raw_fd());
        let again = Path::new(&again);
        assert!(
            has_no_name(&File::open(again).unwrap()),
            "setup: it has a name"
        );
        for volume in [&NO_FILE_ID_HERE, &NEW_FILE_ID_HERE] {
            let _volume = VolumeIs::new(volume);
            assert_eq!(path_names(again, &held).unwrap(), None);
        }
    }

    /// The same file by its disk and by the network share Windows makes of
    /// every disk, which says NTFS as well. Only an administrator can open the
    /// share, as the runner of the CI is.
    #[cfg(windows)]
    #[test]
    fn a_file_on_a_network_share_that_says_ntfs_is_not_one_of_a_known_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "").unwrap();
        assert!(keeps_numbers_of(&File::open(&path).unwrap()), "on its disk");
        let shared = path.to_str().unwrap().replacen(':', "$", 1);
        match File::open(format!(r"\\localhost\{shared}")) {
            Ok(file) => assert!(!keeps_numbers_of(&file), "on the share"),
            Err(e) if std::env::var_os("CI").is_none() => println!("no share here: {e}"),
            Err(e) => panic!("setup: the share of the disk: {e}"),
        }
    }

    /// A link has the number of its own disk, and one that leads nowhere has
    /// one all the same, where that disk keeps them.
    #[cfg(unix)]
    #[test]
    fn a_number_is_given_only_where_the_disk_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let kept = keeps_numbers(dir.path());
        let (file, link) = (dir.path().join("file"), dir.path().join("link"));
        std::fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        for path in [&file, &link] {
            let meta = std::fs::symlink_metadata(path).unwrap();
            let number = kept_number(path, &meta);
            assert_eq!(number.is_some(), kept, "{}", path.display());
            let _volume = VolumeIs::new(&NEW_FILE_ID_HERE);
            assert!(kept_number(path, &meta).is_none(), "{}", path.display());
        }
    }
}
