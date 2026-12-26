// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Which volume a local path is on, as a text that stays the same when the
//! volume is mounted again and differs between two volumes.
//!
//! A path alone does not say it: two USB drives take turns at one mount point,
//! or one drive letter. A device number does not either, since the second drive
//! gets the number the first one left.

use std::path::Path;

/// The volume that holds `path`, which must exist. `None` when the system
/// gives nothing that lasts, and then no volume may be taken for another.
pub fn volume_id(path: &Path) -> Option<String> {
    imp::volume_id(path)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    // `f_type` values, from linux/magic.h and the ZFS sources.
    const EXT: u32 = 0xEF53;
    const BTRFS: u32 = 0x9123_683E;
    const ZFS: u32 = 0x2FC1_2FC1;
    const TMPFS: u32 = 0x0102_1994;

    pub fn volume_id(path: &Path) -> Option<String> {
        let device = std::fs::metadata(path).ok()?.dev();
        // The type is 32 bits wide, sign-extended on some platforms.
        let kind = rustix::fs::statfs(path).ok()?.f_type as u32;
        let fsid = rustix::fs::statvfs(path).ok()?.f_fsid;
        match kind {
            // Made from the UUID of the file system.
            EXT | BTRFS | ZFS if fsid != 0 => return Some(format!("fsid:{fsid:016x}")),
            // Gone with its files at unmount: the device is enough.
            TMPFS => return Some(format!("tmpfs:{device:x}:{fsid:016x}")),
            _ => {}
        }
        // Elsewhere (XFS, FAT, exFAT, NTFS) `f_fsid` is only the device number.
        if let Some(uuid) = uuid_of_device(device) {
            return Some(format!("uuid:{uuid}"));
        }
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let number = format!(
            "{}:{}",
            rustix::fs::major(device),
            rustix::fs::minor(device)
        );
        network_source(&mounts, &number)
    }

    /// The UUID udev published for a block device.
    fn uuid_of_device(device: u64) -> Option<String> {
        std::fs::read_dir("/dev/disk/by-uuid")
            .ok()?
            .flatten()
            .find(|entry| std::fs::metadata(entry.path()).is_ok_and(|meta| meta.rdev() == device))
            .and_then(|entry| entry.file_name().into_string().ok())
    }

    /// The share a network mount shows, from the text of `mountinfo`. Only for
    /// the types whose source names a server and a folder: the source of
    /// another FUSE mount is often the name of its program.
    pub(super) fn network_source(mounts: &str, number: &str) -> Option<String> {
        mounts.lines().find_map(|line| {
            // `id parent major:minor root mount options [tags] - type source ...`
            let (mount, file_system) = line.split_once(" - ")?;
            if mount.split(' ').nth(2)? != number {
                return None;
            }
            let mut fields = file_system.split(' ');
            let (kind, source) = (fields.next()?, fields.next()?);
            matches!(
                kind,
                "nfs" | "nfs4" | "cifs" | "smb3" | "fuse.sshfs" | "fuse.rclone"
            )
            .then(|| format!("{kind}:{source}"))
        })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub fn volume_id(path: &Path) -> Option<String> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `path` is NUL-terminated and alive for the call, and `stat`
        // is a valid buffer for one `statfs`.
        if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: the call above succeeded, so it filled the structure.
        let stat = unsafe { stat.assume_init() };
        // SAFETY: the kernel ends these fixed arrays with a NUL, and they live
        // as long as `stat`.
        let (kind, source, mount) = unsafe {
            (
                CStr::from_ptr(stat.f_fstypename.as_ptr()),
                CStr::from_ptr(stat.f_mntfromname.as_ptr()),
                CStr::from_ptr(stat.f_mntonname.as_ptr()),
            )
        };
        if let Some(uuid) = volume_uuid(mount) {
            return Some(format!("uuid:{uuid:032x}"));
        }
        let kind = kind.to_str().ok()?;
        matches!(kind, "smbfs" | "nfs" | "afpfs" | "webdav")
            .then(|| format!("{kind}:{}", source.to_string_lossy()))
    }

    /// `ATTR_VOL_UUID` of the volume mounted at `mount`, `None` when it has none.
    fn volume_uuid(mount: &CStr) -> Option<u128> {
        /// The answer: its own length, then the 16 bytes asked for.
        #[repr(C)]
        struct Answer {
            length: u32,
            uuid: [u8; 16],
        }
        // SAFETY: `attrlist` is a plain structure of integers, valid when zero.
        let mut request: libc::attrlist = unsafe { std::mem::zeroed() };
        request.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        request.volattr = libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID;
        let mut answer = Answer {
            length: 0,
            uuid: [0; 16],
        };
        let size = std::mem::size_of::<Answer>();
        // SAFETY: `mount` is NUL-terminated, and both pointers are to live
        // values of the sizes given.
        let status = unsafe {
            libc::getattrlist(
                mount.as_ptr(),
                std::ptr::from_mut(&mut request).cast(),
                std::ptr::from_mut(&mut answer).cast(),
                size,
                0,
            )
        };
        let uuid = u128::from_be_bytes(answer.uuid);
        (status == 0 && answer.length as usize == size && uuid != 0).then_some(uuid)
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES};

    pub fn volume_id(path: &Path) -> Option<String> {
        // Backup semantics is what opens a folder. A folder where a volume is
        // mounted opens as the root of that volume.
        let folder = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(path)
            .ok()?;
        let (serial, _) = crate::transfer_dag::held_file_id(&folder)?;
        // Some network file systems have no serial and answer 0.
        (serial != 0).then(|| format!("serial:{serial:08x}"))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn volume_id(_path: &std::path::Path) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two folders of one volume give one text, read twice. An overlay, the
    /// root of a container, has no identity that lasts.
    #[test]
    fn folders_of_one_volume_share_its_identity() {
        let dir = tempfile::tempdir().expect("setup: a folder");
        let inner = dir.path().join("inner");
        std::fs::create_dir(&inner).expect("setup: a folder in it");
        let id = volume_id(dir.path());
        assert_eq!(id, volume_id(dir.path()), "read twice");
        assert_eq!(id, volume_id(&inner), "the folder in it");
        #[cfg(target_os = "linux")]
        if rustix::fs::statfs(dir.path())
            .expect("setup: statfs")
            .f_type as u32
            == 0x794C_7630
        {
            return;
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        assert!(id.is_some(), "the temporary folder has no volume identity");
        assert_eq!(volume_id(&dir.path().join("missing")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_network_mount_is_told_by_its_share() {
        let mounts = "\
36 25 0:52 / /mnt/nas rw,relatime shared:9 - cifs //nas/share rw,vers=3.1.1
37 25 0:53 / /mnt/ssh rw,nosuid shared:10 master:2 - fuse.sshfs me@host:/srv rw,user_id=1000
38 25 0:54 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw
39 25 8:1 / /data rw - xfs /dev/sda1 rw
";
        for (number, expected) in [
            ("0:52", Some("cifs://nas/share")),
            ("0:53", Some("fuse.sshfs:me@host:/srv")),
            ("0:54", None),
            ("8:1", None),
            ("0:5", None),
        ] {
            assert_eq!(
                imp::network_source(mounts, number).as_deref(),
                expected,
                "device {number}"
            );
        }
    }
}
