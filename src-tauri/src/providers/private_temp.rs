// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! The permissions of a download's temporary, on Unix: its owner's alone while
//! it is written, and those of any new file once it takes the file's name.
//!
//! A temporary created with the default permissions could be read by the other
//! users of the computer for the whole transfer. It is created 0600 instead
//! ([`options`]), a part an earlier version left is restricted when it is
//! resumed ([`restrict`]), and just before the rename the finished file gets
//! what it always had ([`open_up`]): the permissions of a new file in that
//! folder, also when it replaces one with others.
//!
//! Those are read from an empty file made there and removed at once, not
//! worked out from the umask: a folder's default ACL takes the umask's place,
//! and the umask can only be read by changing it for the whole process. The
//! probe is a file of its own, so that whoever opens it holds nothing of the
//! download.
//!
//! A disk that keeps no Unix permissions (FAT, exFAT, many CIFS mounts) gives
//! every file the same ones, and may refuse to change them. Nothing here fails
//! a download: what cannot be changed stays as it is. On Windows there is
//! nothing to do, and nothing is done.

use std::fs::{File, OpenOptions};
use std::path::Path;

#[cfg(unix)]
const OWNER_ONLY: u32 = 0o600;

/// The options that create a temporary: new, to write, and its owner's alone.
pub(crate) fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, OWNER_ONLY);
    options
}

/// Take the access of other users away from a temporary found on the disk.
pub(crate) fn restrict(file: &File) {
    #[cfg(unix)]
    if let Err(e) = set_mode(file, OWNER_ONLY) {
        tracing::debug!("a download's temporary keeps its permissions: {e}");
    }
    #[cfg(not(unix))]
    let _ = file;
}

/// Give the finished temporary `file`, at `temp`, the permissions of a new file
/// in its folder. Asked for right before the rename, with every byte written.
pub(crate) fn open_up(file: &File, temp: &Path) {
    #[cfg(unix)]
    if let Err(e) = give_a_new_file_s_mode(file, temp) {
        tracing::warn!(
            "{} keeps the permissions of a temporary, its owner's alone: {e}",
            temp.display()
        );
    }
    #[cfg(not(unix))]
    let _ = (file, temp);
}

/// [`open_up`] off the async runtime, for a writer that has closed `temp`.
pub(crate) async fn open_up_closed(temp: &Path) {
    #[cfg(unix)]
    {
        let temp = temp.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            let mut options = OpenOptions::new();
            options.read(true);
            std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
            match options.open(&temp) {
                Ok(file) => open_up(&file, &temp),
                Err(e) => tracing::warn!("{} keeps its permissions: {e}", temp.display()),
            }
        })
        .await;
    }
    #[cfg(not(unix))]
    let _ = temp;
}

#[cfg(unix)]
fn mode_of(file: &File) -> std::io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(file.metadata()?.permissions().mode() & 0o777)
}

#[cfg(unix)]
fn set_mode(file: &File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if mode_of(file)? == mode {
        return Ok(());
    }
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn give_a_new_file_s_mode(file: &File, temp: &Path) -> std::io::Result<()> {
    let mode = mode_of(file)?;
    #[cfg(test)]
    seen::note(temp, mode);
    // Others have access although it was created, or restricted, without: this
    // disk gives its own permissions, which are a new file's already.
    if mode & 0o077 != 0 {
        return Ok(());
    }
    let probe = crate::util::temp_name::unshared_beside(temp)?;
    let plain = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    set_mode(file, mode_of(&plain)?)
}

/// The permissions each temporary had when it was opened up, so that a test
/// sees what a writer that removes or renames its temporary wrote it with.
#[cfg(all(test, unix))]
pub(crate) mod seen {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static SEEN: Mutex<Vec<(PathBuf, u32)>> = Mutex::new(Vec::new());

    pub(super) fn note(temp: &Path, mode: u32) {
        let folder = temp.parent().unwrap().to_path_buf();
        SEEN.lock().unwrap().push((folder, mode));
    }

    /// Check that the one download made into the folder of `published` was
    /// written 0600, and has the permissions of a new file now.
    pub(crate) fn written_privately(published: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let folder = published.parent().unwrap();
        let seen: Vec<u32> = SEEN
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, _)| at == folder)
            .map(|(_, mode)| *mode)
            .collect();
        assert_eq!(seen, [0o600], "the temporary of {}", published.display());
        let plain = folder.join("a new file");
        std::fs::write(&plain, b"").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(published), mode(&plain), "{}", published.display());
        std::fs::remove_file(&plain).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::providers::atomic_write::{
        hand_over_resumable_part, part_record_path_for, AtomicFile, ResumableFile,
    };
    use crate::providers::multi_thread::{
        aerotmp_path_for, create_segmented_temp, segmented_temp_path_for, RangeSourceFingerprint,
    };
    use crate::providers::RemoteEntry;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// A file at `path` with the permissions `mode`, whatever the umask is.
    fn file_with(path: &Path, bytes: &[u8], mode: u32) {
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn version() -> RangeSourceFingerprint {
        let mut entry = RemoteEntry::file("f.bin".into(), "/f.bin".into(), 8);
        entry.metadata.insert("etag".into(), "v1".into());
        RangeSourceFingerprint::of(&entry)
    }

    #[tokio::test]
    async fn a_temporary_is_its_owner_s_while_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("f.bin");
        let name = target.to_str().unwrap();

        let mut atomic = AtomicFile::new_in(name, false).await.unwrap();
        atomic.write_all(b"half").await.unwrap();
        atomic.file_mut().sync_all().await.unwrap();
        assert_eq!(mode(&aerotmp_path_for(&target)), 0o600, "AtomicFile");
        drop(atomic);

        let mut part = ResumableFile::open_fresh(name).await.unwrap();
        part.record_source(&version()).await;
        part.write_all(b"half").await.unwrap();
        assert_eq!(mode(&aerotmp_path_for(&target)), 0o600, "ResumableFile");
        assert_eq!(mode(&part_record_path_for(&target)), 0o600, "its record");
        part.keep_for_resume().await.unwrap();
        assert_eq!(mode(&aerotmp_path_for(&target)), 0o600, "a part kept");

        let segmented = segmented_temp_path_for(&target);
        let made = create_segmented_temp(segmented.clone(), 8).unwrap();
        assert_eq!(mode(&segmented), 0o600, "a segmented temporary");
        drop(made);
    }

    /// A part and its record as the versions before this one left them.
    #[tokio::test]
    async fn an_earlier_version_s_part_is_restricted_and_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("f.bin");
        let name = target.to_str().unwrap();
        let mut part = ResumableFile::open_fresh(name).await.unwrap();
        part.record_source(&version()).await;
        part.write_all(b"half").await.unwrap();
        part.keep_for_resume().await.unwrap();
        let temp = aerotmp_path_for(&target);
        for path in [&temp, &part_record_path_for(&target)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let mut part = ResumableFile::open_resume(name).await.unwrap();
        assert_eq!(part.offset(), 4);
        assert_eq!(part.recorded_source(), Some(&version()));
        assert_eq!(mode(&temp), 0o600);
        part.write_all(b"more").await.unwrap();
        part.commit().await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"halfmore");
    }

    #[tokio::test]
    async fn a_record_handed_over_with_its_part_is_its_owner_s() {
        let dir = tempfile::tempdir().unwrap();
        if !crate::providers::atomic_write::claims_lock_in(dir.path()) {
            return;
        }
        let (from, to) = (dir.path().join("from.bin"), dir.path().join("to.bin"));
        let mut part = ResumableFile::open_fresh(from.to_str().unwrap())
            .await
            .unwrap();
        part.record_source(&version()).await;
        part.write_all(b"half").await.unwrap();
        part.keep_for_resume().await.unwrap();
        assert!(hand_over_resumable_part(&from, &to).await.unwrap());
        assert_eq!(mode(&aerotmp_path_for(&to)), 0o600);
        assert_eq!(mode(&part_record_path_for(&to)), 0o600);
    }

    /// Run `body` under each umask in a child process of its own: the umask
    /// is the whole process's, so it cannot be set next to other tests.
    fn under_each_umask(test: &str, body: impl std::future::Future<Output = ()>) {
        const CHILD: &str = "AEROFTP_TEST_UMASK_CHILD";
        if let Ok(umask) = std::env::var(CHILD) {
            let umask = u32::from_str_radix(&umask, 8).unwrap();
            // SAFETY: a plain libc call, in a process that runs this test only.
            unsafe { libc::umask(umask as libc::mode_t) };
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(body);
            println!("ran under {umask:03o}");
            return;
        }
        let module = module_path!().split_once("::").unwrap().1;
        for umask in ["022", "002", "027", "077", "000"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{module}::{test}")])
                .args(["--nocapture", "--test-threads=1"])
                .env(CHILD, umask)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && said.contains(&format!("ran under {umask}")),
                "umask {umask}\n{said}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// The permissions of a downloaded file are those a new file gets, whether
    /// it takes a free name or replaces a file, and whatever that one had.
    #[test]
    fn a_downloaded_file_has_the_permissions_of_a_new_file() {
        under_each_umask(
            "a_downloaded_file_has_the_permissions_of_a_new_file",
            async {
                // SAFETY: as above; read by setting it, and put back.
                let umask = unsafe {
                    let now = libc::umask(0);
                    libc::umask(now);
                    now as u32
                };
                let new_file = 0o666 & !umask;
                for existing in [None, Some(0o600), Some(0o644)] {
                    for writer in ["atomic", "fresh", "resumed", "segmented"] {
                        let dir = tempfile::tempdir().unwrap();
                        let target: PathBuf = dir.path().join("f.bin");
                        let name = target.to_str().unwrap();
                        if let Some(mode) = existing {
                            file_with(&target, b"old", mode);
                        }
                        match writer {
                            "atomic" => {
                                let mut file = AtomicFile::new_in(name, false).await.unwrap();
                                file.write_all(b"new").await.unwrap();
                                file.commit().await.unwrap();
                            }
                            "fresh" => {
                                let mut file = ResumableFile::open_fresh(name).await.unwrap();
                                file.write_all(b"new").await.unwrap();
                                file.commit().await.unwrap();
                            }
                            "resumed" => {
                                // As the versions before this one left it.
                                file_with(&aerotmp_path_for(&target), b"n", new_file);
                                let mut file = ResumableFile::open_resume(name).await.unwrap();
                                assert_eq!(file.offset(), 1);
                                file.write_all(b"ew").await.unwrap();
                                file.commit().await.unwrap();
                            }
                            _ => {
                                let temp = segmented_temp_path_for(&target);
                                let made = create_segmented_temp(temp.clone(), 3).unwrap();
                                std::fs::write(&temp, b"new").unwrap();
                                made.publish(&target).await.unwrap();
                            }
                        }
                        let case = format!("{writer} over {existing:?}, umask {umask:03o}");
                        assert_eq!(std::fs::read(&target).unwrap(), b"new", "{case}");
                        assert_eq!(mode(&target), new_file, "{case}");
                        assert_eq!(
                            std::fs::read_dir(dir.path()).unwrap().count(),
                            1,
                            "{case}: something is left beside it"
                        );
                    }
                }
            },
        );
    }

    /// A disk that refuses a change of permissions resumes its parts as before:
    /// `/proc` is one, and its `comm` can be written.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_part_whose_permissions_cannot_be_changed_is_still_resumed() {
        let part = Path::new("/proc/self/comm");
        let only_mine = std::fs::Permissions::from_mode(0o600);
        assert!(std::fs::set_permissions(part, only_mine).is_err(), "setup");
        let before = mode(part);
        crate::providers::atomic_write::temp_claim::open_to_append(part).unwrap();
        assert_eq!(mode(part), before);
    }

    /// A folder whose default ACL decides the permissions of its new files:
    /// the umask has no part in them, and a named user keeps its access.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_downloaded_file_has_what_its_folder_s_default_acl_gives() {
        let acl_of = |path: &Path| {
            let said = std::process::Command::new("getfacl")
                .args(["--omit-header", "--absolute-names", "--numeric"])
                .arg(path)
                .output()
                .unwrap();
            String::from_utf8(said.stdout).unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let set = std::process::Command::new("setfacl")
            .args(["-d", "-m", "u::rwx,g::rwx,o::---,u:65534:rwx,m::rwx"])
            .arg(dir.path())
            .status();
        if !set.is_ok_and(|status| status.success()) {
            eprintln!("SKIP: no setfacl, or no ACL on this file system");
            return;
        }
        let plain = dir.path().join("plain");
        std::fs::write(&plain, b"").unwrap();
        assert_eq!(mode(&plain), 0o660, "setup: the ACL decides, not the umask");

        let target = dir.path().join("f.bin");
        let mut file = AtomicFile::new_in(target.to_str().unwrap(), false)
            .await
            .unwrap();
        file.write_all(b"new").await.unwrap();
        assert!(
            acl_of(&aerotmp_path_for(&target)).contains("mask::---"),
            "the named user reads the temporary"
        );
        file.commit().await.unwrap();
        assert_eq!(acl_of(&target), acl_of(&plain));
    }
}
