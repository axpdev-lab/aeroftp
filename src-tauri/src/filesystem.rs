//! Filesystem utilities for AeroFile Places Sidebar
//!
//! Provides the Tauri commands for local filesystem navigation and management, among them:
//! - `get_user_directories`: Standard XDG user directories (cross-platform via `dirs` crate)
//! - `list_mounted_volumes`: Mounted filesystem volumes with space info
//! - `list_subdirectories`: Subdirectories of a given path (for tree/breadcrumb)
//! - `eject_volume`: Unmount/eject a removable volume
//! - `get_file_properties`: Detailed metadata (permissions, ownership, symlinks, timestamps)
//! - `calculate_folder_size`: Recursive folder size, file count, and directory count
//! - `cancel_folder_size`: Stop a running `calculate_folder_size` walk
//! - `delete_to_trash`: Move file/directory to system trash (via `trash` crate)
//! - `list_trash_items`: List items in system trash (FreeDesktop spec / macOS)
//! - `restore_trash_item`: Restore a trash item to its original location
//! - `empty_trash`: Permanently delete all items in system trash
//! - `find_duplicate_files`: Scan directory for duplicate files (exact BLAKE3 or non-identical via shared engine)
//! - `scan_disk_usage`: Disk usage tree for treemap visualization
//! - `volumes_changed`: Fast change detection for mounted volumes (hash-based)

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::folder_size::FolderSizeResult;
use serde::Serialize;
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::{LazyLock, Mutex};
// Unconditional since find_duplicate_files reports its progress on every
// platform; the volume-watcher emitters below are the linux/windows ones.
use tauri::Emitter;
#[cfg(target_os = "linux")]
use tracing::{error, info, warn};
#[cfg(not(target_os = "linux"))]
use tracing::{info, warn};

// ─── Path validation ────────────────────────────────────────────────────────

/// Validate a filesystem path. Rejects null bytes, `..` traversal, and excessive length.
pub fn validate_path(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err("Path must be absolute".into());
    }
    if path.len() > 4096 {
        return Err("Path exceeds 4096 character limit".to_string());
    }
    if path.contains('\0') {
        return Err("Path contains null bytes".to_string());
    }
    for component in Path::new(path).components() {
        if matches!(component, Component::ParentDir) {
            return Err("Path traversal ('..') not allowed".to_string());
        }
    }
    Ok(())
}

// ─── Structs ────────────────────────────────────────────────────────────────

/// A standard user directory (Home, Desktop, Documents, etc.)
#[derive(Serialize, Clone)]
pub struct UserDirectory {
    pub key: String,
    pub path: String,
    pub icon: String,
}

/// Information about a mounted filesystem volume.
#[derive(Serialize, Clone)]
pub struct VolumeInfo {
    pub name: String,
    pub mount_point: String,
    pub volume_type: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub fs_type: String,
    pub is_ejectable: bool,
}

/// An unmounted partition detected via lsblk, or UDisks2 in a snap (mountable by user).
#[derive(Serialize, Clone)]
pub struct UnmountedPartition {
    pub name: String,
    pub device: String,
    pub fs_type: String,
    pub size_bytes: u64,
}

/// A subdirectory entry for tree/breadcrumb navigation.
// Debug + PartialEq so the pin in `main_thread_tests` can assert that the async
// wrapper returns exactly what the blocking body computed.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SubDirectory {
    pub name: String,
    pub path: String,
    pub has_children: bool,
}

// ─── Well-known hidden directories ──────────────────────────────────────────

/// Hidden directories that should still be shown in listings.
const WELL_KNOWN_HIDDEN: &[&str] = &[
    ".config", ".local", ".ssh", ".gnupg", ".cargo", ".rustup", ".npm", ".nvm", ".vscode", ".git",
];

// ─── Command 1: get_user_directories ────────────────────────────────────────

/// Returns standard user directories detected via the `dirs` crate.
/// Only directories that exist on disk are included.
///
/// `async` on purpose: every mapping ends in a `path.exists()`, which is a
/// `stat(2)`, and a home directory can live on an NFS/SMB/SSHFS mount whose
/// server has gone away. A sync command runs on the main thread (the GTK
/// thread on Linux), so one unreachable mount here freezes the whole window
/// for as long as the mount's own timeout, with no spinner and nothing the
/// user can tell apart from a crash. `spawn_blocking` keeps the syscalls on
/// the blocking pool.
#[tauri::command]
pub async fn get_user_directories() -> Vec<UserDirectory> {
    tokio::task::spawn_blocking(get_user_directories_blocking)
        .await
        .unwrap_or_else(|err| {
            warn!("get_user_directories blocking task failed: {err}");
            Vec::new()
        })
}

fn get_user_directories_blocking() -> Vec<UserDirectory> {
    let mappings: Vec<(Option<PathBuf>, &str, &str)> = vec![
        (dirs::home_dir(), "home", "Home"),
        (dirs::desktop_dir(), "desktop", "Monitor"),
        (dirs::document_dir(), "documents", "FileText"),
        (dirs::picture_dir(), "pictures", "Image"),
        (dirs::audio_dir(), "music", "Music"),
        (dirs::download_dir(), "downloads", "Download"),
        (dirs::video_dir(), "videos", "Video"),
    ];

    let mut dirs = Vec::new();
    for (maybe_path, key, icon) in mappings {
        if let Some(path) = maybe_path {
            if path.exists() {
                dirs.push(UserDirectory {
                    key: key.to_string(),
                    path: path.to_string_lossy().to_string(),
                    icon: icon.to_string(),
                });
            }
        }
    }
    info!("Detected {} user directories", dirs.len());
    dirs
}

// ─── Command 2: list_mounted_volumes ────────────────────────────────────────

/// Returns all mounted filesystem volumes, excluding pseudo-filesystems.
/// Uses platform-specific detection.
#[tauri::command]
pub async fn list_mounted_volumes() -> Result<Vec<VolumeInfo>, String> {
    #[cfg(target_os = "linux")]
    {
        list_mounted_volumes_linux().await
    }
    #[cfg(target_os = "macos")]
    {
        list_mounted_volumes_macos().await
    }
    #[cfg(target_os = "windows")]
    {
        list_mounted_volumes_windows().await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Ok(Vec::new())
    }
}

/// Pseudo-filesystem types to exclude from volume listings.
/// NOTE: `fuse.gvfsd-fuse` is here intentionally: the GVFS FUSE root mount at
/// `/run/user/<uid>/gvfs` is filtered out, and individual GVFS network shares are
/// enumerated separately by the GVFS scanning block in `list_mounted_volumes_linux()`.
/// Do NOT remove `fuse.gvfsd-fuse` without also removing the GVFS block (audit fix FS-004).
#[cfg(target_os = "linux")]
const PSEUDO_FS_TYPES: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "tmpfs",
    "cgroup",
    "cgroup2",
    "overlay",
    "squashfs",
    "devpts",
    "securityfs",
    "pstore",
    "efivarfs",
    "bpf",
    "autofs",
    "mqueue",
    "hugetlbfs",
    "debugfs",
    "tracefs",
    "fusectl",
    "configfs",
    "ramfs",
    "rpc_pipefs",
    "nfsd",
    "fuse.portal",
    "fuse.gvfsd-fuse",
];

/// Network filesystem types.
#[cfg(target_os = "linux")]
const NETWORK_FS_TYPES: &[&str] = &["nfs", "nfs4", "cifs", "smbfs", "fuse.sshfs"];

/// Error marker of `list_mounted_volumes` when the snap may not read the mount
/// table: its `mount-observe` plug, which snapd never connects on its own, is
/// not connected. The sidebar shows the command that connects it.
#[cfg(target_os = "linux")]
pub const MOUNT_OBSERVE_NOT_CONNECTED: &str = "MOUNT_OBSERVE_NOT_CONNECTED";

/// The message for a mount table that could not be read: led by
/// [`MOUNT_OBSERVE_NOT_CONNECTED`] when a snap is refused it, since that is the
/// one cause the user can fix, the plain error otherwise.
#[cfg(target_os = "linux")]
fn mount_table_error(err: &std::io::Error, in_snap: bool) -> String {
    if in_snap && err.kind() == std::io::ErrorKind::PermissionDenied {
        format!(
            "{MOUNT_OBSERVE_NOT_CONNECTED}: cannot read /proc/mounts ({err}); \
             connect the plug with `sudo snap connect aeroftp:mount-observe`"
        )
    } else {
        format!("Failed to read /proc/mounts: {err}")
    }
}

/// The message for a local path the system refuses. A snap reaches `/media`,
/// `/run/media` and `/mnt` through its `removable-media` plug, which snapd never
/// connects on its own, so a mounted partition can be refused after a good mount.
pub(crate) fn local_path_refused(path: &Path, err: &std::io::Error) -> String {
    #[cfg(target_os = "linux")]
    {
        refused_message(path, err, in_snap())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        format!("Failed to read directory: {err}")
    }
}

#[cfg(target_os = "linux")]
fn refused_message(path: &Path, err: &std::io::Error, in_snap: bool) -> String {
    let removable = ["/media", "/run/media", "/mnt"]
        .iter()
        .any(|root| path.starts_with(root));
    if in_snap && removable && err.kind() == std::io::ErrorKind::PermissionDenied {
        format!(
            "cannot read {} ({err}); in the snap, connect the plug with `sudo snap connect aeroftp:removable-media`. If it is already connected, check the directory permissions",
            path.display()
        )
    } else {
        format!("Failed to read directory: {err}")
    }
}

/// Error marker when the snap may not reach the UDisks2 service: its `udisks2` plug,
/// which snapd never connects on its own, is not connected. The sidebar shows the
/// command that connects it.
#[cfg(target_os = "linux")]
pub const UDISKS2_NOT_CONNECTED: &str = "UDISKS2_NOT_CONNECTED";

#[cfg(target_os = "linux")]
fn in_snap() -> bool {
    std::env::var_os("SNAP").is_some()
}

#[cfg(target_os = "linux")]
async fn list_mounted_volumes_linux() -> Result<Vec<VolumeInfo>, String> {
    let content =
        std::fs::read_to_string("/proc/mounts").map_err(|e| mount_table_error(&e, in_snap()))?;

    // Pre-load volume labels from /dev/disk/by-label/
    let label_map = build_label_map();
    // Inside a snap this is the snap's own mount table, see `snap_shares_mount`.
    let snap_home = in_snap().then(|| std::env::var("SNAP_REAL_HOME").unwrap_or_default());

    let mut volumes = Vec::new();

    for (device, mount_point, fs_type) in listed_mounts(&content, snap_home.as_deref()) {
        // Get disk space via statvfs(2)
        let (total_bytes, free_bytes) = get_disk_space(&mount_point);

        // Determine volume type
        let volume_type = classify_volume(&mount_point, fs_type);
        let is_ejectable = volume_type == "removable" || volume_type == "network";

        // Determine volume name
        let name = resolve_volume_name(device, &mount_point, &label_map);

        volumes.push(VolumeInfo {
            name,
            mount_point,
            volume_type,
            total_bytes,
            free_bytes,
            fs_type: fs_type.to_string(),
            is_ejectable,
        });
    }

    // ── GVFS network shares (mounted via Nautilus/gio) ──
    // GVFS shares appear as subdirectories of /run/user/<uid>/gvfs/,
    // not as separate entries in /proc/mounts.
    if let Some(uid) = get_current_uid() {
        let gvfs_dir = format!("/run/user/{}/gvfs", uid);
        if let Ok(entries) = std::fs::read_dir(&gvfs_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let mount_point = path.to_string_lossy().to_string();
                let dir_name = entry.file_name().to_string_lossy().to_string();
                let name = parse_gvfs_share_name(&dir_name);
                let (total_bytes, free_bytes) = get_disk_space(&mount_point);

                volumes.push(VolumeInfo {
                    name,
                    mount_point,
                    volume_type: "network".to_string(),
                    total_bytes,
                    free_bytes,
                    fs_type: gvfs_fs_type(&dir_name),
                    is_ejectable: true, // Can be unmounted
                });
            }
        }
    }

    info!("Detected {} mounted volumes", volumes.len());
    Ok(volumes)
}

/// The mounts of a `/proc/mounts` table that are volumes, as (device, mount
/// point, filesystem type). `snap_home` is the user's real home when the
/// table is a snap's own: then only the mounts it shares with the host count,
/// each mount point once.
#[cfg(target_os = "linux")]
fn listed_mounts<'a>(content: &'a str, snap_home: Option<&str>) -> Vec<(&'a str, String, &'a str)> {
    let mut seen = std::collections::HashSet::new();
    let mut listed = Vec::new();
    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let (device, fs_type) = (parts[0], parts[2]);
        let mount_point = unescape_octal(parts[1]);

        // Skip pseudo-filesystems
        if PSEUDO_FS_TYPES.contains(&fs_type) {
            continue;
        }

        // Skip system mount points
        if should_skip_mount_point(&mount_point) {
            continue;
        }
        if let Some(home) = snap_home {
            if !snap_shares_mount(&mount_point, fs_type, home) || !seen.insert(mount_point.clone())
            {
                continue;
            }
        }
        listed.push((device, mount_point, fs_type));
    }
    listed
}

/// Whether a mount in a snap's mount table is one of the host's that the snap
/// sees at the host's own path, and so a volume the user can open.
///
/// Under strict confinement `/proc/mounts` is the snap's mount namespace: the
/// base snap at `/`, its runtime bind mounts (`/etc`, `/home`, `/usr/lib/modules`,
/// `/usr/lib/firmware`, `/var/lib/snapd`, fonts, the `/snap` squashfs images), and
/// the whole host again under `/var/lib/snapd/hostfs`, which listed the host's
/// EFI partition and every volume twice. The host mounts the snap shares at the
/// same path are the removable-media ones (`/media`, `/run/media`, `/mnt`) and a
/// network or FUSE mount the user made in their real home (`SNAP_REAL_HOME`).
#[cfg(target_os = "linux")]
fn snap_shares_mount(mount_point: &str, fs_type: &str, real_home: &str) -> bool {
    if mount_point.starts_with("/var/lib/snapd/") || mount_point.starts_with("/snap/") {
        return false;
    }
    if ["/media/", "/run/media/", "/mnt/"]
        .iter()
        .any(|prefix| mount_point.starts_with(prefix))
    {
        return true;
    }
    let real_home = real_home.trim_end_matches('/');
    // A FUSE mount reports `fuse` (pCloud Drive) or `fuse.<name>` (rclone,
    // sshfs); `fuseblk` is a block device and comes under the paths above.
    let user_mount =
        NETWORK_FS_TYPES.contains(&fs_type) || fs_type == "fuse" || fs_type.starts_with("fuse.");
    user_mount
        && !real_home.is_empty()
        && mount_point
            .strip_prefix(real_home)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Get the current user's UID (for GVFS path).
#[cfg(target_os = "linux")]
fn get_current_uid() -> Option<u32> {
    // SAFETY: getuid() is always safe and has no failure mode
    Some(unsafe { libc::getuid() })
}

/// Parse a GVFS directory name into a friendly display name.
///
/// Examples:
/// - `smb-share:server=mycloudex2ultra.local,share=ale` → `ale su mycloudex2ultra.local`
/// - `sftp:host=192.168.1.1,user=root` → `root su 192.168.1.1`
/// - `dav:host=nextcloud.example.com,ssl=true` → `nextcloud.example.com`
/// - `ftp:host=files.example.com` → `files.example.com`
#[cfg(target_os = "linux")]
fn parse_gvfs_share_name(dir_name: &str) -> String {
    // Parse key=value pairs from the part after the colon
    let params_str = dir_name.split(':').skip(1).collect::<Vec<_>>().join(":");
    let mut params = std::collections::HashMap::new();
    for pair in params_str.split(',') {
        if let Some((k, v)) = pair.split_once('=') {
            params.insert(k, v);
        }
    }

    let server = params
        .get("server")
        .or(params.get("host"))
        .copied()
        .unwrap_or("");
    let share = params.get("share").copied();
    let user = params.get("user").copied();

    // Build friendly name: "share su server" or "user su server" or just "server"
    if let Some(share) = share {
        if server.is_empty() {
            share.to_string()
        } else {
            format!("{} su {}", share, server)
        }
    } else if let Some(user) = user {
        if server.is_empty() {
            user.to_string()
        } else {
            format!("{} su {}", user, server)
        }
    } else if !server.is_empty() {
        server.to_string()
    } else {
        // Fallback: use the raw directory name
        dir_name.to_string()
    }
}

/// Determine filesystem type from GVFS directory name prefix.
#[cfg(target_os = "linux")]
fn gvfs_fs_type(dir_name: &str) -> String {
    if dir_name.starts_with("smb-share:") {
        "cifs".to_string()
    } else if dir_name.starts_with("sftp:") {
        "sftp".to_string()
    } else if dir_name.starts_with("ftp:") {
        "ftp".to_string()
    } else if dir_name.starts_with("dav:") || dir_name.starts_with("davs:") {
        "webdav".to_string()
    } else if dir_name.starts_with("nfs:") {
        "nfs".to_string()
    } else if dir_name.starts_with("afp:") {
        "afp".to_string()
    } else if dir_name.starts_with("mtp:") || dir_name.starts_with("gphoto2:") {
        // Phone / camera already mounted via gvfs: not a network share.
        // Product browsing still prefers the MTP provider session; this only
        // fixes volume classification (bonus, APPENDIX-MTP/04).
        "mtp".to_string()
    } else {
        "network".to_string()
    }
}

/// Check if a mount point should be skipped (system pseudo-paths).
#[cfg(target_os = "linux")]
fn should_skip_mount_point(mount_point: &str) -> bool {
    // Always skip /proc, /sys, /dev (except /dev/shm)
    if mount_point.starts_with("/proc") || mount_point.starts_with("/sys") {
        return true;
    }

    // Skip /dev/* except /dev/shm
    if mount_point.starts_with("/dev") && mount_point != "/dev/shm" {
        return true;
    }

    // Skip /run/* except /run/media
    if mount_point.starts_with("/run/") && !mount_point.starts_with("/run/media") {
        return true;
    }
    // Skip /run itself (exact match)
    if mount_point == "/run" {
        return true;
    }

    // Skip boot/EFI partitions (system-only, like Nautilus)
    // Covers /boot/efi (GRUB), /boot (kernel), /efi (systemd-boot)
    if mount_point == "/boot/efi" || mount_point == "/boot" || mount_point == "/efi" {
        return true;
    }

    false
}

/// Classify a volume as internal, removable, or network.
#[cfg(target_os = "linux")]
fn classify_volume(mount_point: &str, fs_type: &str) -> String {
    // Network filesystems
    if NETWORK_FS_TYPES.contains(&fs_type) {
        return "network".to_string();
    }

    // Removable media paths
    if mount_point.starts_with("/media/") || mount_point.starts_with("/run/media/") {
        return "removable".to_string();
    }

    // /mnt/ can be network or removable
    if mount_point.starts_with("/mnt/") {
        if NETWORK_FS_TYPES.contains(&fs_type) {
            return "network".to_string();
        }
        return "removable".to_string();
    }

    "internal".to_string()
}

/// Get disk space (total, free) in bytes for a mount point using `statvfs(2)`.
/// Uses the `libc` crate directly: no subprocess spawning.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn get_disk_space(mount_point: &str) -> (u64, u64) {
    // Unescape octal sequences in mount point (e.g. \040 for space)
    let unescaped = unescape_octal(mount_point);
    filesystem_space(Path::new(&unescaped))
        .map(|space| (space.total, space.available))
        .unwrap_or((0, 0))
}

/// The size of the filesystem that holds a path, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilesystemSpace {
    pub total: u64,
    /// Free blocks, including those reserved for the superuser.
    pub free: u64,
    /// Free bytes this user can write.
    pub available: u64,
}

/// The size of the filesystem holding `path` (any file or folder on it), from
/// `statvfs(2)`: no subprocess.
#[cfg(unix)]
pub fn filesystem_space(path: &Path) -> std::io::Result<FilesystemSpace> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c_path is a valid NUL-terminated CString, stat is zero-initialized
    // and passed by mutable pointer. statvfs only writes to the provided buffer.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stat) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stat
    };
    #[allow(clippy::unnecessary_cast)]
    let block = stat.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    Ok(FilesystemSpace {
        total: stat.f_blocks as u64 * block,
        free: stat.f_bfree as u64 * block,
        available: stat.f_bavail as u64 * block,
    })
}

/// The size of the volume holding `path` (any file or folder on it), from
/// `GetDiskFreeSpaceExW`.
#[cfg(windows)]
pub fn filesystem_space(path: &Path) -> std::io::Result<FilesystemSpace> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the three
    // out-pointers are valid u64 locals the call only writes.
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut available as *mut u64),
            Some(&mut total as *mut u64),
            Some(&mut free as *mut u64),
        )
    }
    .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(FilesystemSpace {
        total,
        free,
        available,
    })
}

/// Build a map of device paths to volume labels from /dev/disk/by-label/.
#[cfg(target_os = "linux")]
fn build_label_map() -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let label_dir = Path::new("/dev/disk/by-label");
    if let Ok(entries) = std::fs::read_dir(label_dir) {
        for entry in entries.flatten() {
            let label = entry.file_name().to_string_lossy().to_string();
            // Resolve the symlink to get the actual device path
            if let Ok(target) = std::fs::canonicalize(entry.path()) {
                let device_path = target.to_string_lossy().to_string();
                map.insert(device_path, label);
            }
        }
    }
    map
}

/// Resolve a human-readable volume name.
/// Priority: label from /dev/disk/by-label/ > mount point basename > device basename.
#[cfg(target_os = "linux")]
fn resolve_volume_name(
    device: &str,
    mount_point: &str,
    label_map: &std::collections::HashMap<String, String>,
) -> String {
    // Try to resolve device to canonical path for label lookup
    if let Ok(canonical) = std::fs::canonicalize(device) {
        let canonical_str = canonical.to_string_lossy().to_string();
        if let Some(label) = label_map.get(&canonical_str) {
            // Unescape octal sequences common in /dev/disk/by-label (e.g. \x20 for space)
            return unescape_label(label);
        }
    }

    // Fallback to mount point basename
    let basename = Path::new(mount_point)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    if basename.is_empty() || basename == "/" {
        // Root filesystem
        "System".to_string()
    } else {
        basename
    }
}

/// Unescape octal-encoded characters (e.g. `\040` → space, `\011` → tab).
/// Used for both /proc/mounts mount points and /dev/disk/by-label/ entries.
///
/// Multi-byte UTF-8 characters (e.g. "é" = `\303\251`) are handled correctly
/// by accumulating consecutive escaped bytes and decoding them as UTF-8.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unescape_octal(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    // Buffer for accumulating consecutive octal-escaped bytes (UTF-8 sequences)
    let mut byte_buf: Vec<u8> = Vec::new();

    while i < len {
        if bytes[i] == b'\\'
            && i + 3 < len
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 1] < b'8'
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 2] < b'8'
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 3] < b'8'
        {
            // Parse 3 octal digits
            let o1 = bytes[i + 1] - b'0';
            let o2 = bytes[i + 2] - b'0';
            let o3 = bytes[i + 3] - b'0';
            let byte_val = (o1 << 6) | (o2 << 3) | o3;
            byte_buf.push(byte_val);
            i += 4;
        } else {
            // Flush accumulated byte buffer as UTF-8
            if !byte_buf.is_empty() {
                result.push_str(&String::from_utf8_lossy(&byte_buf));
                byte_buf.clear();
            }
            result.push(bytes[i] as char);
            i += 1;
        }
    }
    // Flush any remaining bytes
    if !byte_buf.is_empty() {
        result.push_str(&String::from_utf8_lossy(&byte_buf));
    }
    result
}

/// Unescape octal-encoded characters in volume labels.
/// Delegates to `unescape_octal` for backward compatibility.
#[cfg(target_os = "linux")]
fn unescape_label(label: &str) -> String {
    unescape_octal(label)
}

// ─── macOS implementation ───────────────────────────────────────────────────

#[cfg(target_os = "macos")]
async fn list_mounted_volumes_macos() -> Result<Vec<VolumeInfo>, String> {
    let mut volumes = Vec::new();

    // List /Volumes/ entries
    let volumes_dir = Path::new("/Volumes");
    if let Ok(entries) = std::fs::read_dir(volumes_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let mount_point = path.to_string_lossy().to_string();
            let name = entry.file_name().to_string_lossy().to_string();
            let (total_bytes, free_bytes) = get_disk_space(&mount_point);

            // Determine if removable (non-root volumes under /Volumes are typically removable)
            let volume_type = if name == "Macintosh HD" || mount_point == "/" {
                "internal"
            } else {
                "removable"
            };

            volumes.push(VolumeInfo {
                name,
                mount_point,
                volume_type: volume_type.to_string(),
                total_bytes,
                free_bytes,
                fs_type: "apfs".to_string(),
                is_ejectable: volume_type == "removable",
            });
        }
    }

    // Always include root if not already
    let has_root = volumes.iter().any(|v| v.mount_point == "/");
    if !has_root {
        let (total, free) = get_disk_space("/");
        volumes.insert(
            0,
            VolumeInfo {
                name: "Macintosh HD".to_string(),
                mount_point: "/".to_string(),
                volume_type: "internal".to_string(),
                total_bytes: total,
                free_bytes: free,
                fs_type: "apfs".to_string(),
                is_ejectable: false,
            },
        );
    }

    info!("Detected {} mounted volumes (macOS)", volumes.len());
    Ok(volumes)
}

// ─── Windows implementation (GAP-C02: real volume enumeration) ──────────────

#[cfg(target_os = "windows")]
async fn list_mounted_volumes_windows() -> Result<Vec<VolumeInfo>, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };

    // Win32 drive type constants (windows-rs 0.58 returns u32, not enum)
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;

    // SAFETY: GetLogicalDrives takes no arguments and has no pointer preconditions;
    // its u32 bitmask result is checked against zero right below.
    let drive_mask = unsafe { GetLogicalDrives() };
    if drive_mask == 0 {
        return Err("GetLogicalDrives failed".to_string());
    }

    let mut volumes = Vec::new();

    for i in 0u32..26 {
        if drive_mask & (1 << i) == 0 {
            continue;
        }

        let letter = (b'A' + i as u8) as char;
        let root: Vec<u16> = format!("{}:\\", letter)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let root_pcwstr = PCWSTR(root.as_ptr());

        // Drive type classification
        // SAFETY: root_pcwstr points into the live NUL-terminated root Vec<u16>,
        // which outlives this call.
        let drive_type = unsafe { GetDriveTypeW(root_pcwstr) };
        let (volume_type, is_ejectable) = match drive_type {
            DRIVE_REMOVABLE => ("removable", true),
            DRIVE_FIXED => ("internal", false),
            DRIVE_REMOTE => ("network", false),
            DRIVE_CDROM => ("optical", true),
            _ => ("unknown", false),
        };

        // Volume name and filesystem type
        let mut vol_name_buf = [0u16; 256];
        let mut fs_name_buf = [0u16; 64];
        // SAFETY: root_pcwstr is the live NUL-terminated root string, and the
        // Some buffers are the live writable vol_name_buf and fs_name_buf arrays.
        let vol_ok = unsafe {
            GetVolumeInformationW(
                root_pcwstr,
                Some(&mut vol_name_buf),
                None,
                None,
                None,
                Some(&mut fs_name_buf),
            )
        };

        let vol_name = if vol_ok.is_ok() {
            let len = vol_name_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(vol_name_buf.len());
            OsString::from_wide(&vol_name_buf[..len])
                .to_string_lossy()
                .to_string()
        } else {
            String::new()
        };

        let fs_type = if vol_ok.is_ok() {
            let len = fs_name_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(fs_name_buf.len());
            OsString::from_wide(&fs_name_buf[..len])
                .to_string_lossy()
                .to_lowercase()
        } else {
            "unknown".to_string()
        };

        // Disk space
        let mut free_bytes_available = 0u64;
        let mut total_bytes = 0u64;
        let mut _total_free = 0u64;
        // SAFETY: root_pcwstr points into the live NUL-terminated root Vec<u16>,
        // and each out pointer addresses a distinct initialized u64 local.
        let _ = unsafe {
            GetDiskFreeSpaceExW(
                root_pcwstr,
                Some(&mut free_bytes_available as *mut u64),
                Some(&mut total_bytes as *mut u64),
                Some(&mut _total_free as *mut u64),
            )
        };

        // Skip ejected or empty removable/optical slots. After a safe-remove (or an
        // always-empty card-reader / optical bay) the drive letter lingers in
        // GetLogicalDrives but has no media, so GetVolumeInformationW fails and the
        // reported size is 0. Without this, PLACES kept a ghost "Removable Disk (X:)
        // 0 B / 0 B" row after a successful eject (#351). The frontend already
        // re-enumerates after eject, so dropping the no-media slot here makes the row
        // disappear, matching Explorer's behaviour for a removed volume.
        if matches!(volume_type, "removable" | "optical") && vol_ok.is_err() && total_bytes == 0 {
            continue;
        }

        // Display name: "Volume Name (X:)" or "Local Disk (X:)"
        let display_name = if vol_name.is_empty() {
            match volume_type {
                "removable" => format!("Removable Disk ({}:)", letter),
                "network" => format!("Network Drive ({}:)", letter),
                "optical" => format!("CD/DVD Drive ({}:)", letter),
                _ => format!("Local Disk ({}:)", letter),
            }
        } else {
            format!("{} ({}:)", vol_name, letter)
        };

        volumes.push(VolumeInfo {
            name: display_name,
            mount_point: format!("{}:\\", letter),
            volume_type: volume_type.to_string(),
            total_bytes,
            free_bytes: free_bytes_available,
            fs_type,
            is_ejectable,
        });
    }

    info!("Detected {} mounted volumes (Windows)", volumes.len());
    Ok(volumes)
}

// ─── Command 3: list_subdirectories ─────────────────────────────────────────

/// Returns subdirectories of the given path, sorted alphabetically (case-insensitive).
/// Used for breadcrumb dropdowns and tree expansion in the Places sidebar.
/// Skips hidden directories unless they are well-known (e.g. `.config`, `.ssh`).
///
/// `async` is not decoration here, it is the fix for the worst instance of the
/// main-thread problem in this crate. A synchronous `#[tauri::command]` runs on
/// the main thread, which on Linux is the GTK thread, and this one:
///
///   * takes its path **straight from the frontend**, so the caller chooses
///     which mount we walk into;
///   * stats it twice (`exists`, `is_dir`), then `read_dir`s it, then stats
///     every entry, then `read_dir`s each subdirectory again for the expand
///     chevron. That is O(entries) syscalls, not one;
///   * has no timeout of its own anywhere, so on a dead NFS/SMB/SSHFS mount it
///     blocks in the kernel for however long that mount was configured to wait.
///
/// Sync, that is a frozen window with no spinner. On the blocking pool it is a
/// tree node that stays on "Loading...", and the rest of the app keeps working.
#[tauri::command]
pub async fn list_subdirectories(path: String) -> Result<Vec<SubDirectory>, String> {
    tokio::task::spawn_blocking(move || list_subdirectories_blocking(path))
        .await
        .unwrap_or_else(|err| {
            warn!("list_subdirectories blocking task failed: {err}");
            Err("Failed to read directory".to_string())
        })
}

fn list_subdirectories_blocking(path: String) -> Result<Vec<SubDirectory>, String> {
    validate_path(&path)?;

    let dir_path = Path::new(&path);
    if !dir_path.exists() {
        return Err("Path does not exist".to_string());
    }
    if !dir_path.is_dir() {
        return Err("Path is not a directory".to_string());
    }

    let entries =
        std::fs::read_dir(dir_path).map_err(|_| "Failed to read directory".to_string())?;

    let mut subdirs: Vec<SubDirectory> = Vec::new();

    for entry in entries.flatten() {
        let entry_path = entry.path();

        // Only include directories (follow symlinks)
        if !entry_path.is_dir() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().to_string();

        // Skip hidden directories unless well-known
        if name.starts_with('.') && !WELL_KNOWN_HIDDEN.contains(&name.as_str()) {
            continue;
        }

        // Check if this directory has any subdirectory children (for tree expand chevron)
        let has_children = dir_has_subdirectory(&entry_path);

        subdirs.push(SubDirectory {
            name,
            path: entry_path.to_string_lossy().to_string(),
            has_children,
        });
    }

    // Sort alphabetically, case-insensitive
    subdirs.sort_by_key(|a| a.name.to_lowercase());

    Ok(subdirs)
}

/// Efficiently check if a directory contains at least one subdirectory.
/// Reads only a limited number of entries to avoid performance issues on large directories.
fn dir_has_subdirectory(path: &Path) -> bool {
    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => return false, // Permission denied or other error
    };

    // Check up to 100 entries for a subdirectory
    for entry in entries.take(100).flatten() {
        if entry.path().is_dir() {
            return true;
        }
    }
    false
}

// ─── Command 4: eject_volume ────────────────────────────────────────────────

/// Ejects/unmounts a removable volume.
/// On Linux, tries `udisksctl unmount` first, then falls back to `umount`.
/// On macOS, uses `diskutil eject`.
#[tauri::command]
pub async fn eject_volume(mount_point: String) -> Result<String, String> {
    validate_path(&mount_point)?;

    let mp = Path::new(&mount_point);
    if !mp.exists() {
        return Err(format!("Mount point does not exist: {}", mount_point));
    }

    info!("Attempting to eject volume: {}", mount_point);

    #[cfg(target_os = "linux")]
    {
        eject_volume_linux(&mount_point).await
    }
    #[cfg(target_os = "macos")]
    {
        eject_volume_macos(&mount_point).await
    }
    #[cfg(target_os = "windows")]
    {
        eject_volume_windows(&mount_point).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err("Volume ejection is not supported on this platform".to_string())
    }
}

#[cfg(target_os = "linux")]
fn validate_device_path(path: &str) -> Result<(), String> {
    if !path.starts_with("/dev/") {
        return Err("Device path must start with /dev/".to_string());
    }
    // Reject shell metacharacters
    const FORBIDDEN: &[char] = &[';', '|', '&', '$', '`', '(', ')', '\n', '\r'];
    if path.contains(FORBIDDEN) {
        return Err("Device path contains forbidden characters".to_string());
    }
    // Must match /dev/[a-zA-Z0-9/_-]+
    let suffix = &path[5..]; // after "/dev/"
    if suffix.is_empty()
        || !suffix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '/' || c == '_' || c == '-')
    {
        return Err("Device path contains invalid characters".to_string());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn eject_volume_linux(mount_point: &str) -> Result<String, String> {
    // GVFS mounts (Nautilus network shares) need `gio mount -u`: not udisksctl/umount
    if mount_point.contains("/gvfs/") {
        let result = std::process::Command::new("gio")
            .args(["mount", "-u", mount_point])
            .output()
            .map_err(|e| format!("Failed to execute gio mount -u: {}", e))?;

        if result.status.success() {
            let msg = format!("GVFS share unmounted successfully: {}", mount_point);
            info!("{}", msg);
            return Ok(msg);
        }
        let stderr = String::from_utf8_lossy(&result.stderr);
        return Err(format!(
            "Failed to unmount GVFS share {}: {}",
            mount_point,
            stderr.trim()
        ));
    }

    // First, try to find the device for this mount point from /proc/mounts
    let device = find_device_for_mount(mount_point);

    // A snap reaches the service directly, and has no other way to unmount.
    if let (true, Some(dev)) = (in_snap(), device.clone()) {
        validate_device_path(&dev)?;
        tokio::task::spawn_blocking(move || udisks::unmount(&dev))
            .await
            .map_err(|e| format!("Unmount task failed: {e}"))??;
        let msg = format!("Volume unmounted successfully: {mount_point}");
        info!("{}", msg);
        return Ok(msg);
    }

    // Try udisksctl first (user-level, no sudo needed)
    if let Some(ref dev) = device {
        // AF-RUST-C01: Validate device path before passing to subprocess
        validate_device_path(dev)?;

        let result = std::process::Command::new("udisksctl")
            .args(["unmount", "-b", dev])
            .output();

        if let Ok(output) = result {
            if output.status.success() {
                let msg = format!(
                    "Volume unmounted successfully via udisksctl: {}",
                    mount_point
                );
                info!("{}", msg);
                return Ok(msg);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!("udisksctl unmount failed: {}", stderr);
        }
    }

    // Fallback to umount
    let result = std::process::Command::new("umount")
        .arg(mount_point)
        .output()
        .map_err(|e| format!("Failed to execute umount: {}", e))?;

    if result.status.success() {
        let msg = format!("Volume unmounted successfully: {}", mount_point);
        info!("{}", msg);
        return Ok(msg);
    }

    // For FUSE-based network mounts (sshfs, rclone, etc.), try fusermount
    for cmd in &["fusermount3", "fusermount"] {
        if let Ok(output) = std::process::Command::new(cmd)
            .args(["-u", mount_point])
            .output()
        {
            if output.status.success() {
                let msg = format!("Volume unmounted successfully via {}: {}", cmd, mount_point);
                info!("{}", msg);
                return Ok(msg);
            }
        }
    }

    let stderr = String::from_utf8_lossy(&result.stderr);
    Err(format!(
        "Failed to unmount {}: {}",
        mount_point,
        stderr.trim()
    ))
}

/// Find the device path associated with a mount point by reading /proc/mounts.
#[cfg(target_os = "linux")]
fn find_device_for_mount(mount_point: &str) -> Option<String> {
    let content = std::fs::read_to_string("/proc/mounts").ok()?;
    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && unescape_octal(parts[1]) == mount_point {
            return Some(parts[0].to_string());
        }
    }
    None
}

#[cfg(target_os = "macos")]
async fn eject_volume_macos(mount_point: &str) -> Result<String, String> {
    let result = std::process::Command::new("diskutil")
        .args(["eject", mount_point])
        .output()
        .map_err(|e| format!("Failed to execute diskutil: {}", e))?;

    if result.status.success() {
        let msg = format!("Volume ejected successfully: {}", mount_point);
        info!("{}", msg);
        Ok(msg)
    } else {
        let stderr = String::from_utf8_lossy(&result.stderr);
        Err(format!(
            "Failed to eject {}: {}",
            mount_point,
            stderr.trim()
        ))
    }
}

/// Eject a removable volume on Windows.
///
/// Mirrors the tray "Safely Remove Hardware and Eject Media" behaviour by
/// invoking the Shell.Application COM "Eject" verb on the drive, via a
/// PowerShell child process (same shell-out strategy as the Linux/macOS arms,
/// no extra crate dependency).
///
/// `mount_point` arrives as a drive root such as `E:\`; we derive the bare
/// drive letter `E:` and validate it strictly (`^[A-Za-z]:$`) before
/// interpolating it into the command, mirroring `validate_device_path`.
#[cfg(target_os = "windows")]
async fn eject_volume_windows(mount_point: &str) -> Result<String, String> {
    // Derive the bare drive letter, e.g. "E:\\" or "E:/" or "E:" -> "E:".
    let trimmed = mount_point.trim();
    let drive = trimmed.trim_end_matches(['\\', '/']);

    // Strict validation: exactly one ASCII letter followed by a colon.
    let bytes = drive.as_bytes();
    let valid = bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if !valid {
        return Err(format!("Invalid Windows drive letter: {}", mount_point));
    }

    // Namespace(17) = ssfDRIVES (This PC); ParseName(<drive>) selects the drive;
    // InvokeVerb('Eject') performs the safe removal.
    //
    // InvokeVerb('Eject') is fire-and-forget: the shell completes the eject
    // asynchronously and the COM object must stay alive until it finishes. A
    // process that only calls InvokeVerb and exits immediately tears down the COM
    // object before the eject completes, so the drive is never removed yet the
    // verb still returns success (silent false positive). We therefore poll until
    // the drive disappears and map the outcome to a meaningful exit code
    // (0 = ejected, 1 = still present) so a genuine failure surfaces as Err and
    // raises the failure toast instead of a fake success.
    let script = format!(
        "$sh = New-Object -comObject Shell.Application; \
         $sh.Namespace(17).ParseName('{drive}').InvokeVerb('Eject'); \
         $deadline = (Get-Date).AddSeconds(10); \
         while ((Test-Path '{drive}') -and (Get-Date) -lt $deadline) {{ Start-Sleep -Milliseconds 200 }}; \
         if (Test-Path '{drive}') {{ exit 1 }} else {{ exit 0 }}",
        drive = drive
    );

    // #351: hidden_command suppresses the console window flash powershell would
    // otherwise pop up when spawned from the GUI process.
    let result = crate::hidden_command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .map_err(|e| format!("Failed to execute powershell: {}", e))?;

    if result.status.success() {
        let msg = format!("Volume ejected successfully: {}", drive);
        info!("{}", msg);
        Ok(msg)
    } else {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            // exit 1 from the poll: the drive is still present after the timeout,
            // typically because a file or app is still holding it open.
            Err(format!(
                "Failed to eject {}: the drive is still in use",
                drive
            ))
        } else {
            Err(format!("Failed to eject {}: {}", drive, detail))
        }
    }
}

// ─── Unmounted Partition Detection ────────────────────────────────────────────

/// List unmounted partitions via `lsblk -J -b` (Linux only).
/// Shows partitions that exist on disk but are not currently mounted,
/// allowing users to mount them from the sidebar (like Nautilus).
#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn list_unmounted_partitions() -> Result<Vec<UnmountedPartition>, String> {
    if in_snap() {
        return tokio::task::spawn_blocking(udisks::unmounted_partitions)
            .await
            .map_err(|e| format!("Partition list task failed: {e}"))?;
    }
    let output = std::process::Command::new("lsblk")
        .args([
            "-J",
            "-b",
            "-o",
            "NAME,SIZE,TYPE,FSTYPE,LABEL,MOUNTPOINT,PARTTYPE",
        ])
        .output()
        .map_err(|e| format!("Failed to run lsblk: {}", e))?;

    if !output.status.success() {
        return Err("lsblk returned non-zero exit code".to_string());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).map_err(|e| format!("Failed to parse lsblk JSON: {}", e))?;

    let mut partitions = Vec::new();

    let devices = parsed["blockdevices"]
        .as_array()
        .ok_or("Invalid lsblk output: missing blockdevices")?;

    // Collect partitions from top-level and children
    let mut all_parts: Vec<&serde_json::Value> = Vec::new();
    for dev in devices {
        let dev_type = dev["type"].as_str().unwrap_or("");
        if dev_type == "part" {
            all_parts.push(dev);
        }
        if let Some(children) = dev["children"].as_array() {
            for child in children {
                if child["type"].as_str().unwrap_or("") == "part" {
                    all_parts.push(child);
                }
            }
        }
    }

    for part in all_parts {
        // Skip if already mounted
        if !part["mountpoint"].is_null() && !part["mountpoint"].as_str().unwrap_or("").is_empty() {
            continue;
        }

        // Some lsblk versions return size as string, not number (audit fix FS-002)
        let size = part["size"]
            .as_u64()
            .or_else(|| part["size"].as_str().and_then(|s| s.parse::<u64>().ok()))
            .unwrap_or(0);
        partitions.extend(listable_partition(
            part["name"].as_str().unwrap_or(""),
            part["fstype"].as_str().unwrap_or(""),
            size,
            part["label"].as_str().unwrap_or(""),
            part["parttype"].as_str().unwrap_or(""),
        ));
    }

    info!("Detected {} unmounted partitions", partitions.len());
    Ok(partitions)
}

/// Whether `part_type` (lsblk `PARTTYPE`, UDisks `Partition.Type`) names an EFI
/// system partition: the GPT type GUID, or the MBR type `0xef`.
#[cfg(target_os = "linux")]
fn is_efi_system_partition(part_type: &str) -> bool {
    let part_type = part_type.trim().to_ascii_lowercase();
    part_type == "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" || part_type == "0xef"
}

/// The sidebar row of an unmounted partition, unless it is one a user has no
/// reason to mount.
#[cfg(target_os = "linux")]
fn listable_partition(
    name_raw: &str,
    fs_type: &str,
    size: u64,
    label: &str,
    part_type: &str,
) -> Option<UnmountedPartition> {
    // Skip partitions with no filesystem (MSR, unformatted)
    if fs_type.is_empty() {
        return None;
    }

    // Skip swap partitions
    if fs_type == "swap" || fs_type == "linux-swap" {
        return None;
    }

    // Skip the EFI system partition by its type. A size rule (vfat under
    // 1 GB) also hid every small FAT stick a user plugs in.
    if is_efi_system_partition(part_type) {
        return None;
    }

    // Skip recovery partitions
    let label_lower = label.to_lowercase();
    if label_lower.contains("recovery")
        || label_lower.contains("windows re")
        || label_lower.contains("winre")
    {
        return None;
    }

    Some(UnmountedPartition {
        name: if label.is_empty() { name_raw } else { label }.to_string(),
        device: format!("/dev/{name_raw}"),
        fs_type: fs_type.to_string(),
        size_bytes: size,
    })
}

/// Partitions, mounting and unmounting through the UDisks2 service. A snap cannot
/// use `lsblk` and `udisksctl`: `lsblk` needs `hardware-observe`, with the broad
/// capabilities it grants, and neither core22 nor the snap ships `udisksctl`. The
/// one `udisks2` plug covers all three here.
#[cfg(target_os = "linux")]
mod udisks {
    use super::{listable_partition, UnmountedPartition, UDISKS2_NOT_CONNECTED};
    use std::collections::HashMap;
    use zbus::blocking::connection::Builder;
    use zbus::blocking::Connection;
    use zbus::zvariant::{Array, OwnedObjectPath, OwnedValue, Value};

    const SERVICE: &str = "org.freedesktop.UDisks2";
    const BLOCK: &str = "org.freedesktop.UDisks2.Block";
    const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
    const PARTITION: &str = "org.freedesktop.UDisks2.Partition";
    const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
    const LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

    type Interfaces = HashMap<String, HashMap<String, OwnedValue>>;
    type Objects = HashMap<OwnedObjectPath, Interfaces>;

    /// The message for a call the snap's confinement refused, led by the marker
    /// the sidebar reads, since that is the one cause the user can fix.
    fn not_connected(detail: &str) -> String {
        format!(
            "{UDISKS2_NOT_CONNECTED}: {detail}; \
             connect the plug with `sudo snap connect aeroftp:udisks2`"
        )
    }

    /// The message for a failed call. Only a refusal is blamed on the plug: a
    /// refused authorization or a busy device has nothing to do with it.
    fn call_failed(action: &str, error_name: Option<&str>, detail: &str) -> String {
        if error_name == Some(ACCESS_DENIED) {
            not_connected(detail)
        } else {
            format!("Failed to {action}: {detail}")
        }
    }

    fn failure(action: &str, error: &zbus::Error) -> String {
        let name = match error {
            zbus::Error::MethodError(name, _, _) => Some(name.as_str()),
            _ => None,
        };
        call_failed(action, name, &error.to_string())
    }

    /// A bus that refuses the snap is the plug. Any other failure to reach it keeps
    /// its own message: the plug may be connected already.
    fn connect_failed(error: &zbus::Error) -> String {
        match error {
            zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
                not_connected(&format!("the system bus refused the connection ({error})"))
            }
            _ => format!("Failed to reach the system bus: {error}"),
        }
    }

    fn system_bus() -> Result<Connection, String> {
        Connection::system().map_err(|e| connect_failed(&e))
    }

    /// The connection for the partition list. A service that does not answer must not
    /// keep the sidebar loading. Mount and unmount have no such limit: they can wait
    /// for the user at an authorization prompt.
    fn listing_bus() -> Result<Connection, String> {
        Builder::system()
            .and_then(|builder| builder.method_timeout(LIST_TIMEOUT).build())
            .map_err(|e| connect_failed(&e))
    }

    fn string_of(properties: &HashMap<String, OwnedValue>, key: &str) -> String {
        properties
            .get(key)
            .and_then(|value| value.downcast_ref::<&str>().ok())
            .unwrap_or("")
            .to_string()
    }

    /// The rows for what the service reports: a block device that is a partition
    /// with a filesystem mounted nowhere, which the service does not ask to hide.
    fn partitions_in(objects: &Objects) -> Vec<UnmountedPartition> {
        let mut found: Vec<UnmountedPartition> = objects
            .values()
            .filter(|interfaces| interfaces.contains_key(PARTITION))
            .filter_map(|interfaces| {
                let block = interfaces.get(BLOCK)?;
                let mounted = interfaces
                    .get(FILESYSTEM)?
                    .get("MountPoints")
                    .and_then(|value| value.downcast_ref::<Array>().ok())
                    .is_some_and(|points| !points.is_empty());
                let hidden = block
                    .get("HintIgnore")
                    .and_then(|value| value.downcast_ref::<bool>().ok())
                    .unwrap_or(false);
                if mounted || hidden {
                    return None;
                }
                let device = block
                    .get("Device")
                    .and_then(|value| Vec::<u8>::try_from(value.try_clone().ok()?).ok())?;
                let device = String::from_utf8_lossy(&device);
                let name = device.trim_end_matches('\0').strip_prefix("/dev/")?;
                let size = block
                    .get("Size")
                    .and_then(|value| value.downcast_ref::<u64>().ok())
                    .unwrap_or(0);
                listable_partition(
                    name,
                    &string_of(block, "IdType"),
                    size,
                    &string_of(block, "IdLabel"),
                    &partition_type(interfaces),
                )
            })
            .collect();
        found.sort_by(|a, b| a.device.cmp(&b.device));
        found
    }

    /// The partition table type of an object (GPT GUID or MBR `0x..`), if any.
    fn partition_type(interfaces: &Interfaces) -> String {
        interfaces
            .get(PARTITION)
            .map(|partition| string_of(partition, "Type"))
            .unwrap_or_default()
    }

    pub(super) fn unmounted_partitions() -> Result<Vec<UnmountedPartition>, String> {
        let bus = listing_bus()?;
        let reply = bus
            .call_method(
                Some(SERVICE),
                "/org/freedesktop/UDisks2",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .map_err(|e| failure("list partitions", &e))?;
        let objects: Objects = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Failed to read the partitions: {e}"))?;
        Ok(partitions_in(&objects))
    }

    /// The service's object for `device`.
    fn object_of(bus: &Connection, device: &str, action: &str) -> Result<OwnedObjectPath, String> {
        let spec: HashMap<&str, Value> = HashMap::from([("path", Value::from(device))]);
        let options: HashMap<&str, Value> = HashMap::new();
        let reply = bus
            .call_method(
                Some(SERVICE),
                "/org/freedesktop/UDisks2/Manager",
                Some("org.freedesktop.UDisks2.Manager"),
                "ResolveDevice",
                &(spec, options),
            )
            .map_err(|e| failure(action, &e))?;
        let objects: Vec<OwnedObjectPath> = reply
            .body()
            .deserialize()
            .map_err(|e| format!("Failed to {action}: {e}"))?;
        objects
            .into_iter()
            .next()
            .ok_or_else(|| format!("Failed to {action}: no such device {device}"))
    }

    /// Mount `device` and return where it landed.
    pub(super) fn mount(device: &str) -> Result<String, String> {
        mount_on(&system_bus()?, device)
    }

    fn mount_on(bus: &Connection, device: &str) -> Result<String, String> {
        let action = format!("mount {device}");
        let object = object_of(bus, device, &action)?;
        let options: HashMap<&str, Value> =
            HashMap::from([("auth.no_user_interaction", Value::from(true))]);
        let reply = bus
            .call_method(
                Some(SERVICE),
                &object,
                Some(FILESYSTEM),
                "Mount",
                &(options,),
            )
            .map_err(|e| failure(&action, &e))?;
        reply
            .body()
            .deserialize()
            .map_err(|e| format!("Failed to {action}: {e}"))
    }

    pub(super) fn unmount(device: &str) -> Result<(), String> {
        unmount_on(&system_bus()?, device)
    }

    fn unmount_on(bus: &Connection, device: &str) -> Result<(), String> {
        let action = format!("unmount {device}");
        let object = object_of(bus, device, &action)?;
        let options: HashMap<&str, Value> = HashMap::new();
        bus.call_method(
            Some(SERVICE),
            &object,
            Some(FILESYSTEM),
            "Unmount",
            &(options,),
        )
        .map_err(|e| failure(&action, &e))?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn owned(value: Value<'_>) -> OwnedValue {
            value.try_to_owned().unwrap()
        }

        /// A block device as the service reports it.
        fn object(
            device: &str,
            fs: &str,
            size: u64,
            label: &str,
            mounted: bool,
            ignore: bool,
        ) -> Interfaces {
            let mut path = device.as_bytes().to_vec();
            path.push(0);
            let points: Vec<Vec<u8>> = if mounted {
                vec![b"/media/x\0".to_vec()]
            } else {
                vec![]
            };
            let block = HashMap::from([
                ("Device".to_string(), owned(Value::from(path))),
                ("IdType".to_string(), owned(Value::from(fs))),
                ("IdLabel".to_string(), owned(Value::from(label))),
                ("Size".to_string(), owned(Value::from(size))),
                ("HintIgnore".to_string(), owned(Value::from(ignore))),
            ]);
            let filesystem =
                HashMap::from([("MountPoints".to_string(), owned(Value::from(points)))]);
            HashMap::from([
                (BLOCK.to_string(), block),
                (FILESYSTEM.to_string(), filesystem),
                (PARTITION.to_string(), HashMap::new()),
            ])
        }

        /// The same object with its partition table type set.
        fn with_type(mut object: Interfaces, part_type: &str) -> Interfaces {
            object
                .get_mut(PARTITION)
                .unwrap()
                .insert("Type".to_string(), owned(Value::from(part_type)));
            object
        }

        fn path(name: &str) -> OwnedObjectPath {
            OwnedObjectPath::try_from(format!("/org/freedesktop/UDisks2/block_devices/{name}"))
                .unwrap()
        }

        #[test]
        fn lists_what_lsblk_would_and_what_the_service_does_not_hide() {
            const GB: u64 = 1 << 30;
            let mut not_a_partition = object("/dev/sdz", "ext4", GB, "", false, false);
            not_a_partition.remove(PARTITION);
            let mut no_filesystem = object("/dev/sdy1", "", GB, "", false, false);
            no_filesystem.remove(FILESYSTEM);
            let objects: Objects = HashMap::from([
                (
                    path("sdb1"),
                    object("/dev/sdb1", "ntfs", 5 * GB, "Data", false, false),
                ),
                (
                    path("sda2"),
                    object("/dev/sda2", "ext4", 2 * GB, "", false, false),
                ),
                (
                    path("sda3"),
                    object("/dev/sda3", "ext4", GB, "", true, false),
                ),
                (
                    path("sda4"),
                    object("/dev/sda4", "ext4", GB, "", false, true),
                ),
                (
                    path("sda5"),
                    with_type(
                        object("/dev/sda5", "vfat", GB / 2, "", false, false),
                        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
                    ),
                ),
                (
                    path("sdc1"),
                    with_type(
                        object("/dev/sdc1", "vfat", GB / 4, "STICK", false, false),
                        "0x0c",
                    ),
                ),
                (
                    path("sda6"),
                    object("/dev/sda6", "ntfs", GB, "Recovery", false, false),
                ),
                (
                    path("sda7"),
                    object("/dev/sda7", "swap", GB, "", false, false),
                ),
                (path("sdz"), not_a_partition),
                (path("sdy1"), no_filesystem),
            ]);
            let listed = partitions_in(&objects);
            let rows: Vec<(&str, &str, &str, u64)> = listed
                .iter()
                .map(|p| {
                    (
                        p.name.as_str(),
                        p.device.as_str(),
                        p.fs_type.as_str(),
                        p.size_bytes,
                    )
                })
                .collect();
            // The EFI system partition goes by its type; a small FAT stick,
            // which the old vfat-under-1-GB rule hid, is listed.
            assert_eq!(
                rows,
                [
                    ("sda2", "/dev/sda2", "ext4", 2 * GB),
                    ("Data", "/dev/sdb1", "ntfs", 5 * GB),
                    ("STICK", "/dev/sdc1", "vfat", GB / 4),
                ]
            );
        }

        #[test]
        fn only_a_refusal_by_the_bus_is_blamed_on_the_plug() {
            let refused = call_failed("mount /dev/sda1", Some(ACCESS_DENIED), "AppArmor policy");
            assert!(refused.starts_with(UDISKS2_NOT_CONNECTED), "{refused}");
            assert!(
                refused.contains("snap connect aeroftp:udisks2"),
                "{refused}"
            );
            for name in [
                Some("org.freedesktop.UDisks2.Error.NotAuthorized"),
                Some("org.freedesktop.UDisks2.Error.DeviceBusy"),
                Some("org.freedesktop.DBus.Error.ServiceUnknown"),
                None,
            ] {
                let message = call_failed("mount /dev/sda1", name, "detail");
                assert_eq!(message, "Failed to mount /dev/sda1: detail");
            }
        }

        #[test]
        fn a_bus_blames_the_plug_only_when_it_refuses_the_connection() {
            use std::io::{Error, ErrorKind};
            use std::sync::Arc;
            let refused = connect_failed(&zbus::Error::InputOutput(Arc::new(Error::from(
                ErrorKind::PermissionDenied,
            ))));
            assert!(refused.starts_with(UDISKS2_NOT_CONNECTED), "{refused}");
            for error in [
                zbus::Error::InputOutput(Arc::new(Error::from(ErrorKind::NotFound))),
                zbus::Error::Handshake("no".to_string()),
            ] {
                let message = connect_failed(&error);
                assert!(
                    message.starts_with("Failed to reach the system bus"),
                    "{message}"
                );
            }
        }

        /// A stand-in for the service, as the two ends of a socket: the calls and
        /// the replies are the real D-Bus ones.
        struct FakeManager;

        #[zbus::interface(name = "org.freedesktop.UDisks2.Manager")]
        impl FakeManager {
            fn resolve_device(
                &self,
                spec: HashMap<String, OwnedValue>,
                _options: HashMap<String, OwnedValue>,
            ) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
                let device = spec
                    .get("path")
                    .and_then(|value| value.downcast_ref::<&str>().ok())
                    .unwrap_or("")
                    .to_string();
                match device.strip_prefix("/dev/") {
                    Some("nothing") | None => Ok(vec![]),
                    Some(name) => Ok(vec![path(name)]),
                }
            }
        }

        struct FakeFilesystem {
            refuse: bool,
            options: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
        }

        impl FakeFilesystem {
            fn outcome(&self, reply: String) -> zbus::fdo::Result<String> {
                if self.refuse {
                    return Err(zbus::fdo::Error::AccessDenied(
                        "AppArmor policy".to_string(),
                    ));
                }
                Ok(reply)
            }
        }

        #[zbus::interface(name = "org.freedesktop.UDisks2.Filesystem")]
        impl FakeFilesystem {
            fn mount(&self, options: HashMap<String, OwnedValue>) -> zbus::fdo::Result<String> {
                let quiet = options
                    .get("auth.no_user_interaction")
                    .and_then(|value| value.downcast_ref::<bool>().ok())
                    .unwrap_or(false);
                self.options.lock().unwrap().push(quiet);
                self.outcome("/media/u/Data".to_string())
            }

            fn unmount(&self, _options: HashMap<String, OwnedValue>) -> zbus::fdo::Result<()> {
                self.outcome(String::new()).map(|_| ())
            }
        }

        #[test]
        fn mount_and_unmount_speak_to_the_service_as_it_expects() {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let options = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = options.clone();
            let service = std::thread::spawn(move || {
                Builder::async_io_unix_stream(theirs)
                    .server(zbus::Guid::generate())
                    .unwrap()
                    .p2p()
                    .serve_at("/org/freedesktop/UDisks2/Manager", FakeManager)
                    .unwrap()
                    .serve_at(
                        path("sda1").as_str(),
                        FakeFilesystem {
                            refuse: false,
                            options: seen.clone(),
                        },
                    )
                    .unwrap()
                    .serve_at(
                        path("denied").as_str(),
                        FakeFilesystem {
                            refuse: true,
                            options: seen,
                        },
                    )
                    .unwrap()
                    .build()
                    .unwrap()
            });
            let bus = Builder::async_io_unix_stream(ours).p2p().build().unwrap();
            let _service = service.join().unwrap();

            assert_eq!(mount_on(&bus, "/dev/sda1").unwrap(), "/media/u/Data");
            assert_eq!(*options.lock().unwrap(), [true]);
            unmount_on(&bus, "/dev/sda1").unwrap();

            // A refusal comes back as the bus reports it, through `failure`.
            for refused in [
                mount_on(&bus, "/dev/denied").unwrap_err(),
                unmount_on(&bus, "/dev/denied").unwrap_err(),
            ] {
                assert!(refused.starts_with(UDISKS2_NOT_CONNECTED), "{refused}");
            }
            let gone = mount_on(&bus, "/dev/nothing").unwrap_err();
            assert_eq!(
                gone,
                "Failed to mount /dev/nothing: no such device /dev/nothing"
            );
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub async fn list_unmounted_partitions() -> Result<Vec<UnmountedPartition>, String> {
    Ok(Vec::new())
}

/// Mount an unmounted partition via `udisksctl` (unprivileged, PolicyKit).
/// Returns the mount point path on success (e.g. "/media/user/Windows").
#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn mount_partition(device: String) -> Result<String, String> {
    validate_device_path(&device)?;

    if in_snap() {
        return tokio::task::spawn_blocking(move || udisks::mount(&device))
            .await
            .map_err(|e| format!("Mount task failed: {e}"))?;
    }

    let output = std::process::Command::new("udisksctl")
        .args(["mount", "-b", &device, "--no-user-interaction"])
        .output()
        .map_err(|e| format!("Failed to run udisksctl: {}", e))?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Parse "Mounted /dev/nvme0n1p3 at /media/axpdev/Windows."
        if let Some(at_pos) = stdout.find(" at ") {
            let mount_point = stdout[at_pos + 4..].trim().trim_end_matches('.');
            info!("Mounted {} at {}", device, mount_point);
            return Ok(mount_point.to_string());
        }
        info!("Mounted {}: {}", device, stdout.trim());
        Ok(stdout.trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("Failed to mount {}: {}", device, stderr.trim()))
    }
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
pub async fn mount_partition(device: String) -> Result<String, String> {
    Err(format!(
        "Mounting partitions is not supported on this platform (device: {})",
        device
    ))
}

// ─── Structs (AeroFile Phase B+C) ───────────────────────────────────────────

/// Detailed file/directory properties including permissions, ownership, and symlink info.
// Debug so the attribute tests can report what they actually got back.
#[derive(Serialize, Clone, Debug)]
pub struct DetailedFileProperties {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
    pub created: Option<String>,
    pub modified: Option<String>,
    pub accessed: Option<String>,
    pub permissions_mode: Option<u32>,
    pub permissions_text: Option<String>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub is_symlink: bool,
    pub link_target: Option<String>,
    pub inode: Option<u64>,
    pub hard_links: Option<u64>,
    /// Read-only flag. On Windows this is the FILE_ATTRIBUTE_READONLY bit; on
    /// Unix it is derived from the owner write bit being clear.
    pub is_readonly: Option<bool>,
    /// Hidden flag. On Windows this is the FILE_ATTRIBUTE_HIDDEN bit; on Unix
    /// it is the dotfile convention (name starts with `.`, excluding `.` and `..`).
    pub is_hidden: Option<bool>,
}

/// An item in the system trash/recycle bin.
#[derive(Serialize, Clone)]
pub struct TrashItem {
    pub id: String,
    pub name: String,
    pub original_path: String,
    pub deleted_at: Option<String>,
    pub size: u64,
    pub is_dir: bool,
}

// ─── Command 5: get_file_properties ─────────────────────────────────────────

/// Returns detailed metadata for a file or directory, including permissions,
/// ownership, timestamps, symlink target, inode, and hard link count.
#[tauri::command]
pub async fn get_file_properties(path: String) -> Result<DetailedFileProperties, String> {
    validate_path(&path)?;

    let metadata = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| "Failed to read file metadata".to_string())?;

    let name = Path::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let to_iso = |time: std::io::Result<std::time::SystemTime>| -> Option<String> {
        time.ok().and_then(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| utc_instant(d.as_secs() as i64))
        })
    };

    let is_symlink = metadata.file_type().is_symlink();
    let link_target = if is_symlink {
        tokio::fs::read_link(&path)
            .await
            .ok()
            .map(|p| p.to_string_lossy().to_string())
    } else {
        None
    };

    // For symlinks, also read the target metadata for size/is_dir
    let effective_metadata = if is_symlink {
        tokio::fs::metadata(&path).await.unwrap_or(metadata.clone())
    } else {
        metadata.clone()
    };

    #[cfg(unix)]
    let (permissions_mode, permissions_text, owner, group, inode, hard_links) = {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode();
        let file_mode = mode & 0o7777;

        let to_rwx = |n: u32| -> String {
            format!(
                "{}{}{}",
                if n & 4 != 0 { "r" } else { "-" },
                if n & 2 != 0 { "w" } else { "-" },
                if n & 1 != 0 { "x" } else { "-" }
            )
        };

        let prefix = if metadata.is_dir() {
            "d"
        } else if is_symlink {
            "l"
        } else {
            "-"
        };
        let text = format!(
            "{}{}{}{}",
            prefix,
            to_rwx((file_mode >> 6) & 7),
            to_rwx((file_mode >> 3) & 7),
            to_rwx(file_mode & 7)
        );

        let uid = metadata.uid();
        let gid = metadata.gid();
        let owner_name = format!("{}", uid);
        let group_name = format!("{}", gid);

        (
            Some(file_mode),
            Some(text),
            Some(owner_name),
            Some(group_name),
            Some(metadata.ino()),
            Some(metadata.nlink()),
        )
    };

    #[cfg(not(unix))]
    let (permissions_mode, permissions_text, owner, group, inode, hard_links) =
        { (None, None, None, None, None, None) };

    // ── Read-only + hidden flags (cross-platform) ──────────────────────────
    #[cfg(unix)]
    let (is_readonly, is_hidden) = {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode();
        // Owner write bit clear → read-only for the current user. Group/other
        // bits are not considered because uid is what the running app sees.
        let ro = mode & 0o200 == 0;
        let hidden = name.starts_with('.') && name != "." && name != "..";
        (Some(ro), Some(hidden))
    };

    #[cfg(windows)]
    let (is_readonly, is_hidden) = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
        let attrs = metadata.file_attributes();
        (
            Some(attrs & FILE_ATTRIBUTE_READONLY != 0),
            Some(attrs & FILE_ATTRIBUTE_HIDDEN != 0),
        )
    };

    #[cfg(not(any(unix, windows)))]
    let (is_readonly, is_hidden) = (None, None);

    Ok(DetailedFileProperties {
        name,
        path: path.clone(),
        size: effective_metadata.len(),
        is_dir: effective_metadata.is_dir(),
        created: to_iso(metadata.created()),
        modified: to_iso(metadata.modified()),
        accessed: to_iso(metadata.accessed()),
        permissions_mode,
        permissions_text,
        owner,
        group,
        is_symlink,
        link_target,
        inode,
        hard_links,
        is_readonly,
        is_hidden,
    })
}

// ─── Command 5b: set_local_file_attributes ──────────────────────────────────

/// Whether this platform can toggle "hidden" as an attribute of the file.
///
/// Windows stores it in the file's attribute word, so it flips in place. Unix
/// has no such attribute: a dotfile is hidden because of its NAME, so the only
/// way to "toggle" it is to rename the file, which can collide with an existing
/// entry and changes the identity every link and bookmark refers to. That is a
/// rename, and it belongs to the rename command where the user can see the new
/// name before committing to it, not behind a checkbox labelled "hidden"
/// (Ehud, #347, 2026-08-03).
#[tauri::command]
pub fn hidden_attribute_is_toggleable() -> bool {
    cfg!(windows)
}

/// Sets the read-only and/or hidden attributes of a local file or directory.
///
/// `None` leaves an attribute untouched, so the caller flips one without having
/// to restate the other and race a change made elsewhere in between.
///
/// Returns the properties re-read from disk rather than the values that were
/// asked for: the dialog then shows what the filesystem actually holds, so an
/// attribute the OS refused or silently normalised cannot be displayed as if it
/// had been applied.
#[tauri::command]
pub async fn set_local_file_attributes(
    path: String,
    read_only: Option<bool>,
    hidden: Option<bool>,
) -> Result<DetailedFileProperties, String> {
    validate_path(&path)?;

    if read_only.is_none() && hidden.is_none() {
        return get_file_properties(path).await;
    }

    if hidden.is_some() && !cfg!(windows) {
        return Err(
            "On this platform a file is hidden by its name, not by an attribute: rename it to start with a dot instead."
                .to_string(),
        );
    }

    let target = path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let metadata = std::fs::symlink_metadata(&target)
            .map_err(|_| "Failed to read file metadata".to_string())?;

        // A symlink has no attributes of its own that either platform can
        // write: `chmod(2)` and `SetFileAttributesW` (without
        // FILE_FLAG_OPEN_REPARSE_POINT) both resolve the link, so honouring the
        // checkbox here would edit a DIFFERENT file than the one whose
        // properties are on screen. On Unix that is not a theoretical tidiness
        // point: a link's own st_mode is always 0o777, so the owner-bit
        // arithmetic below would have written 0o577 onto the target, handing a
        // private 0o600 file to group and other. The properties of the target
        // belong to the target, so refuse and name the file to open instead.
        if metadata.file_type().is_symlink() {
            let shown = std::fs::read_link(&target)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| "its target".to_string());
            return Err(format!(
                "This is a symbolic link. Attributes belong to the file it points at ({shown}); open that file's properties to change them."
            ));
        }

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            use std::os::unix::fs::OpenOptionsExt;
            use std::os::unix::fs::PermissionsExt;

            if let Some(ro) = read_only {
                // The refusal above closes the honest case; O_NOFOLLOW closes
                // the race where the path is swapped for a symlink between the
                // stat and the write. Inspecting and mutating through the same
                // descriptor means the inode we read the mode from is the inode
                // we chmod, with no second path resolution in between.
                // O_PATH would be the exact primitive (a handle to the inode,
                // no read permission needed) but Linux refuses fchmod on an
                // O_PATH descriptor, so the descriptor has to be a real open.
                // `chmod` by path needs ownership, not readability, so opening
                // read-only would newly fail on a file the user owns but cannot
                // read (0o200, 0o000). Those are exactly the private modes this
                // toggle exists to manage, so fall back to the path write when
                // the no-follow open is refused for permissions. The symlink
                // refusal above still holds; what is lost in the fallback is
                // only the TOCTOU hardening, on a path the shipped code has
                // always taken.
                let file = match std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                    .open(&target)
                {
                    Ok(file) => Some(file),
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => None,
                    Err(e) => return Err(format!("Failed to open file: {e}")),
                };
                let metadata = match file.as_ref() {
                    Some(file) => file
                        .metadata()
                        .map_err(|_| "Failed to read file metadata".to_string())?,
                    None => metadata,
                };

                // Only the owner write bit moves. `Permissions::set_readonly`
                // would have been shorter and wrong in both directions: it
                // clears every write bit going in, and on the way out it sets
                // group and other write too, quietly widening a 0o600 file to
                // 0o666. The getter reads the owner bit, so the setter writes
                // exactly that bit and leaves the rest of the mode alone.
                let mode = metadata.mode() & 0o7777;
                let next = if ro { mode & !0o200 } else { mode | 0o200 };
                if next != mode {
                    let failed = match file.as_ref() {
                        Some(file) => {
                            let rc =
                                // SAFETY: file is the live owned File in scope and
                                // as_raw_fd is its descriptor; next is a masked mode.
                                unsafe { libc::fchmod(file.as_raw_fd(), next as libc::mode_t) };
                            rc != 0
                        }
                        None => std::fs::set_permissions(
                            &target,
                            std::fs::Permissions::from_mode(next),
                        )
                        .is_err(),
                    };
                    if failed {
                        return Err(format!(
                            "Failed to set permissions: {}",
                            std::io::Error::last_os_error()
                        ));
                    }
                }
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows::core::HSTRING;
            use windows::Win32::Storage::FileSystem::{
                SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY,
                FILE_FLAGS_AND_ATTRIBUTES,
            };

            let mut attrs = metadata.file_attributes();
            let apply = |attrs: &mut u32, bit: u32, on: bool| {
                if on {
                    *attrs |= bit;
                } else {
                    *attrs &= !bit;
                }
            };
            if let Some(ro) = read_only {
                apply(&mut attrs, FILE_ATTRIBUTE_READONLY.0, ro);
            }
            if let Some(h) = hidden {
                apply(&mut attrs, FILE_ATTRIBUTE_HIDDEN.0, h);
            }
            if attrs != metadata.file_attributes() {
                // SAFETY: the HSTRING temporary lives for the whole call statement,
                // and attrs is a plain u32 of attribute flags.
                unsafe {
                    SetFileAttributesW(
                        &HSTRING::from(target.as_str()),
                        FILE_FLAGS_AND_ATTRIBUTES(attrs),
                    )
                }
                .map_err(|e| format!("Failed to set file attributes: {e}"))?;
            }
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = metadata;
            return Err("Setting file attributes is not supported on this platform".to_string());
        }

        Ok(())
    })
    .await
    .map_err(|e| format!("Failed to set file attributes: {e}"))??;

    get_file_properties(path).await
}

// ─── Command 6: calculate_folder_size ───────────────────────────────────────

/// Totals of a local folder walk so far, tagged with the id of the walk so a
/// dialog showing one folder never takes the numbers of another.
#[derive(Serialize, Clone)]
struct LocalFolderSizeProgress<'a> {
    scan_id: &'a str,
    #[serde(flatten)]
    totals: &'a FolderSizeResult,
}

/// Recursively calculates the total size, file count, and subdirectory count of
/// a folder (see [`crate::folder_size`] for how it is counted and how fast).
///
/// With a `scan_id` the walk reports its totals so far as
/// `local-folder-size-progress` events, and `cancel_folder_size` can stop it.
#[tauri::command]
pub async fn calculate_folder_size(
    app: tauri::AppHandle,
    path: String,
    scan_id: Option<String>,
) -> Result<FolderSizeResult, String> {
    // Registered first, so a cancel that the runtime ran before this command
    // is taken now, even by a path refused just below.
    let registration = crate::folder_size::Registration::new(scan_id);
    validate_path(&path)?;
    tokio::task::spawn_blocking(move || {
        crate::folder_size::scan(
            Path::new(&path),
            crate::folder_size::Limits::default(),
            registration.flag(),
            |totals| {
                if let Some(scan_id) = registration.id() {
                    let _ = app.emit(
                        "local-folder-size-progress",
                        LocalFolderSizeProgress { scan_id, totals },
                    );
                }
            },
        )
    })
    .await
    .map_err(|e| format!("Folder size calculation failed: {e}"))?
}

/// Stops the folder size walk started under `scan_id`: the running one, or the
/// one whose command the runtime has not run yet.
#[tauri::command]
pub async fn cancel_folder_size(scan_id: String) -> Result<(), String> {
    crate::folder_size::cancel(&scan_id);
    Ok(())
}

// ─── Command 7: delete_to_trash ─────────────────────────────────────────────

/// Marker at the start of the error `delete_to_trash` returns when the trash
/// would have to copy the item into the home trash (see `trash_guard`). The
/// frontend matches on it and asks the user how to proceed.
pub(crate) const TRASH_NEEDS_HOME_COPY_MARKER: &str = "TRASH_NEEDS_HOME_COPY";

/// Moves a file or directory to the system trash/recycle bin.
///
/// On Linux, when the item's drive has no trash this user can write, the
/// trash crate copies the item into the home trash across devices. That is
/// refused with [`TRASH_NEEDS_HOME_COPY_MARKER`] unless `allow_home_copy` is
/// set, so a "move to trash" never silently becomes a copy of a large tree
/// into the home folder.
#[tauri::command]
pub async fn delete_to_trash(path: String, allow_home_copy: Option<bool>) -> Result<(), String> {
    validate_path(&path)?;
    let allow_home_copy = allow_home_copy.unwrap_or(false);
    // trash::delete is blocking and, on the copy path, can run for minutes.
    tokio::task::spawn_blocking(move || trash_blocking(&path, allow_home_copy))
        .await
        .map_err(|e| format!("Trash task failed: {e}"))?
}

/// An instant as RFC 3339 in UTC, with its `Z`. The frontend formats these
/// with `new Date(...)`, which reads a date-time without an offset as local
/// time: written as `%Y-%m-%dT%H:%M:%S`, a UTC instant showed shifted by the
/// UTC offset (the AeroFile trash "Deleted" column, the Properties dialog).
pub(crate) fn utc_instant(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// The guarded `trash::delete`, shared by the GUI command and AeroAgent's
/// local trash tool.
pub(crate) fn trash_blocking(path: &str, allow_home_copy: bool) -> Result<(), String> {
    match crate::trash_guard::route_for(Path::new(path)) {
        Some(crate::trash_guard::TrashRoute::HomeCopy { topdir }) if !allow_home_copy => {
            return Err(format!(
                "{TRASH_NEEDS_HOME_COPY_MARKER}: {path} is on {}, which has no trash this user can write; moving it to the trash would copy it into the home trash",
                topdir.display()
            ));
        }
        Some(crate::trash_guard::TrashRoute::ParentNotWritable { parent }) => {
            return Err(format!(
                "Failed to move to trash: permission denied on {}",
                parent.display()
            ));
        }
        _ => {}
    }
    trash::delete(path).map_err(|e| format!("Failed to move to trash: {}", e))
}

// ─── Command 8: list_trash_items ────────────────────────────────────────────

/// Lists items currently in the system trash (up to 200, sorted by deletion time).
/// GAP-C01: Uses `trash` crate for cross-platform support (Linux + Windows).
/// macOS uses manual ~/.Trash scanning (crate doesn't support list on macOS).
#[tauri::command]
pub async fn list_trash_items() -> Result<Vec<TrashItem>, String> {
    // Linux and Windows: use trash crate's os_limited API
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let crate_items =
            trash::os_limited::list().map_err(|e| format!("Failed to list trash: {}", e))?;

        let mut items: Vec<TrashItem> = crate_items
            .iter()
            .map(|item| {
                let name = item.name.to_string_lossy().to_string();
                let original_path = item.original_path().to_string_lossy().to_string();
                let deleted_at = utc_instant(item.time_deleted);

                // Get size and is_dir via metadata (best-effort)
                let (size, is_dir) = trash::os_limited::metadata(item)
                    .map(|m| match m.size {
                        trash::TrashItemSize::Bytes(b) => (b, false),
                        trash::TrashItemSize::Entries(_) => (0, true),
                    })
                    .unwrap_or((0, false));

                TrashItem {
                    id: item.id.to_string_lossy().to_string(),
                    name,
                    original_path,
                    deleted_at,
                    size,
                    is_dir,
                }
            })
            .collect();

        items.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
        items.truncate(200);
        Ok(items)
    }

    // macOS: manual ~/.Trash scanning (trash crate doesn't support list on macOS)
    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir().ok_or("Cannot find home directory")?;
        let trash_dir = home.join(".Trash");

        if !trash_dir.exists() {
            return Ok(Vec::new());
        }

        let mut items = Vec::new();

        if let Ok(entries) = std::fs::read_dir(&trash_dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }

                let (size, is_dir, deleted_at) = match entry.metadata() {
                    Ok(m) => {
                        let deleted = m.modified().ok().and_then(|t| {
                            t.duration_since(std::time::UNIX_EPOCH)
                                .ok()
                                .and_then(|d| utc_instant(d.as_secs() as i64))
                        });
                        (m.len(), m.is_dir(), deleted)
                    }
                    Err(_) => (0, false, None),
                };

                items.push(TrashItem {
                    id: name.clone(),
                    name: name.clone(),
                    original_path: String::new(),
                    deleted_at,
                    size,
                    is_dir,
                });
            }
        }

        items.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
        items.truncate(200);
        Ok(items)
    }
}

// ─── Command 9: restore_trash_item ──────────────────────────────────────────

/// Restores a previously deleted item from the trash back to its original location.
/// GAP-C01: Cross-platform via `trash` crate on Linux + Windows.
#[tauri::command]
pub async fn restore_trash_item(id: String, original_path: String) -> Result<(), String> {
    // Linux and Windows: use trash crate's os_limited API
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let _ = &original_path; // used for validation below

        // Sanitize trash item id
        if id.contains("..") || id.contains('\0') {
            return Err("Invalid trash item ID".to_string());
        }

        // Find the matching item in trash by id
        let all_items =
            trash::os_limited::list().map_err(|e| format!("Failed to list trash: {}", e))?;

        let target = all_items
            .into_iter()
            .find(|item| item.id.to_string_lossy() == id)
            .ok_or_else(|| "Item not found in trash".to_string())?;

        // Ensure parent directory exists before restore
        let restore_path = target.original_path();
        if let Some(parent) = restore_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Failed to create parent directory: {}", e))?;
        }

        trash::os_limited::restore_all([target])
            .map_err(|e| format!("Failed to restore from trash: {}", e))?;

        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let _ = (&id, &original_path);
        Err("Restore from trash is not yet supported on macOS".to_string())
    }
}

// ─── Command 10: empty_trash ────────────────────────────────────────────────

/// Permanently deletes all items in the system trash. Returns the number of items removed.
/// GAP-C01: Cross-platform via `trash` crate on Linux + Windows.
#[tauri::command]
pub async fn empty_trash() -> Result<u64, String> {
    // Linux and Windows: use trash crate's os_limited API
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let items =
            trash::os_limited::list().map_err(|e| format!("Failed to list trash: {}", e))?;

        let count = items.len() as u64;

        if !items.is_empty() {
            trash::os_limited::purge_all(items)
                .map_err(|e| format!("Failed to empty trash: {}", e))?;
        }

        Ok(count)
    }

    // macOS: manual ~/.Trash clearing (trash crate doesn't support purge on macOS)
    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir().ok_or("Cannot find home directory")?;
        let trash_dir = home.join(".Trash");
        let mut count: u64 = 0;

        if trash_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&trash_dir) {
                for entry in entries.filter_map(|e| e.ok()) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with('.') {
                        continue;
                    }
                    let path = entry.path();
                    if path.is_dir() {
                        let _ = std::fs::remove_dir_all(&path);
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                    count += 1;
                }
            }
        }

        Ok(count)
    }
}

// ─── Structs (Duplicate Finder) ─────────────────────────────────────────────

/// A group of duplicate files.
/// For exact mode: hash is the content hash.
/// For non-identical mode: hash may be a representative id (e.g. first file), similarity and distance carry the cluster info.
#[derive(Serialize, Clone)]
pub struct DuplicateGroup {
    pub hash: String,
    pub size: u64,
    pub files: Vec<String>,
    /// "perceptual" / "text" / etc when non-identical; None for exact
    #[serde(skip_serializing_if = "Option::is_none")]
    pub similarity: Option<String>,
    /// Hamming distance of the cluster (representative); None for exact
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance: Option<u32>,
    /// Per-file fuzzy signature, parallel to `files`. None in exact mode, where
    /// `hash` is the one BLAKE3 every member shares.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_hashes: Option<Vec<String>>,
    /// Each entry's own size in bytes, parallel to `files`. Equal to `size` for
    /// every member of an exact group; in fuzzy mode they differ, and the spread
    /// is what tells a re-encode from a genuinely different picture (#347).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_sizes: Option<Vec<u64>>,
}

// ─── Command 11: find_duplicate_files ───────────────────────────────────────

/// What a duplicate scan has got through so far, emitted on
/// `duplicate-scan-progress`. A scan of a real photo library takes long enough
/// that a bare spinner leaves the user unable to tell work from a hang
/// (discussion #347), so the dialog shows these counters and its own clock.
///
/// `phase` is "walk" while the tree is being enumerated and "analyze" while
/// file contents are read and hashed; `files_total` is 0 during the walk, when
/// the total is not yet knowable.
#[derive(Serialize, Clone)]
pub struct DuplicateScanProgress {
    pub scan_id: String,
    pub phase: String,
    pub files_scanned: u64,
    pub dirs_scanned: u64,
    pub bytes_scanned: u64,
    pub max_depth: u32,
    pub files_processed: u64,
    pub files_total: u64,
    pub bytes_processed: u64,
    pub bytes_total: u64,
    pub files_skipped: u64,
    pub current_path: String,
}

/// Emit at most this often. A tick per file would flood the event bridge on a
/// large tree and slow the scan it is reporting on.
const DUPLICATE_PROGRESS_INTERVAL_MS: u128 = 120;

/// Prefix sums of walked file sizes so non-identical analysis byte progress
/// advances past skipped, oversized, below-min or unreadable files in lockstep
/// with `files_processed`, ensuring the final tick equals `bytes_total` (#347).
fn walked_bytes_prefix(walked: &[(PathBuf, u64)]) -> Vec<u64> {
    let mut prefix = Vec::with_capacity(walked.len() + 1);
    prefix.push(0);
    let mut acc: u64 = 0;
    for (_, size) in walked {
        acc = acc.saturating_add(*size);
        prefix.push(acc);
    }
    prefix
}

/// Cumulative walked bytes covered after `files_processed` candidates have been
/// visited (whether signed or skipped).
fn bytes_processed_for_count(prefix: &[u64], files_processed: u64) -> u64 {
    let idx = usize::try_from(files_processed)
        .unwrap_or(usize::MAX)
        .min(prefix.len().saturating_sub(1));
    prefix.get(idx).copied().unwrap_or(0)
}

/// Phase 2 of exact duplicate detection: hashes files that share a byte size,
/// advancing progress counters only after each hash attempt finishes (failed
/// reads included) so an in-flight large file is never reported as completed.
fn hash_exact_size_groups<F, P>(
    size_groups: std::collections::HashMap<u64, Vec<PathBuf>>,
    max_total_hash_bytes: u64,
    mut hasher: F,
    mut emit_progress: P,
) -> std::collections::HashMap<String, (u64, Vec<String>)>
where
    F: FnMut(&Path) -> Result<String, std::io::Error>,
    P: FnMut(u64, u64, u64, u64, u64, bool),
{
    let mut hash_groups: std::collections::HashMap<String, (u64, Vec<String>)> =
        std::collections::HashMap::new();
    let mut total_hash_bytes: u64 = 0;
    let mut budget_exceeded = false;
    // Only the files that share a size are ever hashed, so that (not the whole
    // tree) is the denominator the user should be watching.
    let hash_total: u64 = size_groups
        .values()
        .filter(|files| files.len() >= 2)
        .map(|files| files.len() as u64)
        .sum();
    let hash_bytes_total: u64 = size_groups
        .iter()
        .filter(|(_, files)| files.len() >= 2)
        .map(|(size, files)| size.saturating_mul(files.len() as u64))
        .sum();
    let mut hashed: u64 = 0;
    let mut bytes_hashed: u64 = 0;

    // Emit an initial 0 / total tick before the first hash attempt so a slow
    // first file displays the analysis totals instead of staying stuck on walk.
    if hash_total > 0 {
        emit_progress(0, hash_total, 0, hash_bytes_total, 0, true);
    }

    for (size, files) in size_groups {
        if budget_exceeded {
            break;
        }
        if files.len() < 2 {
            continue;
        }

        for file_path in &files {
            // Check total hash I/O budget
            total_hash_bytes = total_hash_bytes.saturating_add(size);
            if total_hash_bytes > max_total_hash_bytes {
                warn!(
                    "find_duplicate_files: total hash I/O limit ({} bytes) reached",
                    max_total_hash_bytes
                );
                budget_exceeded = true;
                break;
            }
            if let Ok(hash) = hasher(file_path) {
                let entry = hash_groups
                    .entry(hash)
                    .or_insert_with(|| (size, Vec::new()));
                entry.1.push(file_path.to_string_lossy().to_string());
            }
            hashed += 1;
            bytes_hashed = bytes_hashed.saturating_add(size);
            emit_progress(hashed, hash_total, bytes_hashed, hash_bytes_total, 0, false);
        }
    }

    let files_skipped = if budget_exceeded {
        hash_total.saturating_sub(hashed)
    } else {
        0
    };
    emit_progress(
        hashed,
        hash_total,
        bytes_hashed,
        hash_bytes_total,
        files_skipped,
        true,
    );
    hash_groups
}

/// Scans a directory recursively for duplicate files.
/// - mode "exact" (default): byte-identical using BLAKE3 (original behavior).
/// - mode "non-identical": delegates to shared dedupe engine (perceptual for images, simhash for text/SVG).
/// Returns groups sorted by wasted space descending (for non-identical, sizes may vary within group).
#[tauri::command]
pub async fn find_duplicate_files(
    app: tauri::AppHandle,
    path: String,
    min_size: Option<u64>,
    mode: Option<String>,
    // Fuzzy-hash cutoff for non-identical mode: how far apart two signatures may
    // be and still be called duplicates. None keeps the engine defaults (raster
    // <=10, text <=3, other <=100). Exposed because the right threshold is a
    // judgement about the user's own library, not a constant (discussion #347).
    distance: Option<u32>,
    // Frontend-generated operation identity. Progress events are global Tauri
    // events, so without this two overlapping scans interleave their counters.
    scan_id: Option<String>,
) -> Result<Vec<DuplicateGroup>, String> {
    validate_path(&path)?;

    let path_ref = Path::new(&path);
    if !path_ref.is_dir() {
        return Err("Path is not a directory".to_string());
    }

    let min = min_size.unwrap_or(1);
    let scan_id = scan_id.unwrap_or_default();

    let is_non_identical = mode
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("non-identical") || m.eq_ignore_ascii_case("nonidentical"))
        .unwrap_or(false);

    // AF-RUST-H03: Resource exhaustion limits
    const MAX_FILE_COUNT: u64 = 100_000;
    const MAX_TOTAL_HASH_BYTES: u64 = 2_000_000_000; // 2 GB max total hash I/O

    // Phase 0: one walk for both modes, so the progress the user sees is the
    // same shape whichever mode they picked. Non-identical used to let the
    // engine do its own walk (`find_similar_in_dir_checked`, which the agent
    // tool still uses); it now gets the file list from here and reports its own
    // analysis pass through the callback below.
    let walk_started = std::time::Instant::now();
    let mut last_emit = walk_started;
    let mut walked: Vec<(PathBuf, u64)> = Vec::new();
    let mut dirs_scanned: u64 = 0;
    let mut bytes_scanned: u64 = 0;
    let mut max_depth: u32 = 0;
    let mut scan_count: u64 = 0;

    for entry in walkdir::WalkDir::new(&path)
        .follow_links(false)
        .max_depth(100)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        max_depth = max_depth.max(entry.depth() as u32);
        if entry.file_type().is_dir() {
            dirs_scanned += 1;
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        scan_count += 1;
        if scan_count > MAX_FILE_COUNT {
            warn!(
                "find_duplicate_files: file limit ({}) reached, scanning partial results",
                MAX_FILE_COUNT
            );
            break;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        bytes_scanned += size;
        if last_emit.elapsed().as_millis() >= DUPLICATE_PROGRESS_INTERVAL_MS {
            last_emit = std::time::Instant::now();
            let _ = app.emit(
                "duplicate-scan-progress",
                DuplicateScanProgress {
                    scan_id: scan_id.clone(),
                    phase: "walk".to_string(),
                    files_scanned: scan_count,
                    dirs_scanned,
                    bytes_scanned,
                    max_depth,
                    files_processed: 0,
                    files_total: 0,
                    bytes_processed: 0,
                    bytes_total: 0,
                    files_skipped: 0,
                    current_path: entry.path().to_string_lossy().to_string(),
                },
            );
        }
        walked.push((entry.into_path(), size));
    }

    let files_scanned = scan_count.min(MAX_FILE_COUNT);
    // The analysis pass reports against a known total, so the dialog can show a
    // real fraction instead of a number that only goes up.
    let mut emit_analysis = {
        let app = app.clone();
        let mut last = std::time::Instant::now();
        move |files_processed: u64,
              files_total: u64,
              bytes_processed: u64,
              bytes_total: u64,
              files_skipped: u64,
              force: bool| {
            if !force && last.elapsed().as_millis() < DUPLICATE_PROGRESS_INTERVAL_MS {
                return;
            }
            last = std::time::Instant::now();
            let clamped_files = if files_total > 0 {
                files_processed.min(files_total)
            } else {
                files_processed
            };
            let clamped_bytes = if bytes_total > 0 {
                bytes_processed.min(bytes_total)
            } else {
                bytes_processed
            };
            let _ = app.emit(
                "duplicate-scan-progress",
                DuplicateScanProgress {
                    scan_id: scan_id.clone(),
                    phase: "analyze".to_string(),
                    files_scanned,
                    dirs_scanned,
                    bytes_scanned,
                    max_depth,
                    files_processed: clamped_files,
                    files_total,
                    bytes_processed: clamped_bytes,
                    bytes_total,
                    files_skipped,
                    current_path: String::new(),
                },
            );
        }
    };

    if is_non_identical {
        // The perceptual/SimHash logic stays in the shared engine
        // (src-tauri/src/dedupe/) — Phase 1 source of truth. Only the walk moved
        // out, so this call cannot drift from the exact-mode file list.
        let bytes_prefix = walked_bytes_prefix(&walked);
        let bytes_total = *bytes_prefix.last().unwrap_or(&0);
        let paths: Vec<PathBuf> = walked.into_iter().map(|(p, _)| p).collect();
        let paths_total = paths.len() as u64;
        let mut final_skipped = 0;
        let engine_groups = crate::dedupe::find_similar_local_with_progress(
            &paths,
            crate::dedupe::SimilarityMode::NonIdentical,
            distance, // None keeps the engine defaults: raster <=10, text <=3
            min_size,
            &mut |p| {
                final_skipped = p.files_skipped;
                let bytes_done = bytes_processed_for_count(&bytes_prefix, p.files_processed);
                emit_analysis(
                    p.files_processed,
                    p.files_total,
                    bytes_done,
                    bytes_total,
                    p.files_skipped,
                    false,
                );
            },
        );
        // The throttle can swallow the last tick, leaving the bar short of the
        // total for the rest of the dialog's life. Force one at the end.
        emit_analysis(
            paths_total,
            paths_total,
            bytes_processed_for_count(&bytes_prefix, paths_total),
            bytes_total,
            final_skipped,
            true,
        );
        let result: Vec<DuplicateGroup> = engine_groups
            .into_iter()
            .map(|g| DuplicateGroup {
                // Use first file as stable identifier for React key (no single content hash in non-id mode).
                hash: g.files.first().cloned().unwrap_or_default(),
                size: g.size,
                files: g.files,
                similarity: g.modality,
                distance: g.distance,
                file_hashes: g.file_hashes,
                file_sizes: g.file_sizes,
            })
            .collect();
        return Ok(result);
    }

    // Phase 1: group files by size
    let mut size_groups: std::collections::HashMap<u64, Vec<PathBuf>> =
        std::collections::HashMap::new();
    for (file_path, size) in walked {
        if size < min {
            continue;
        }
        size_groups.entry(size).or_default().push(file_path);
    }

    // Phase 2: hash only files with matching sizes (2+ files)
    let hash_groups = hash_exact_size_groups(
        size_groups,
        MAX_TOTAL_HASH_BYTES,
        compute_file_hash,
        emit_analysis,
    );

    // Phase 3: collect groups with 2+ files, sort by wasted space
    let mut result: Vec<DuplicateGroup> = hash_groups
        .into_iter()
        .filter(|(_, (_, files))| files.len() >= 2)
        .map(|(hash, (size, files))| DuplicateGroup {
            hash,
            size,
            // Byte-identical by definition, but carried so the dialog reads one
            // shape whichever mode produced the group.
            file_sizes: Some(vec![size; files.len()]),
            files,
            similarity: None,
            distance: None,
            file_hashes: None,
        })
        .collect();

    result.sort_by(|a, b| {
        let wasted_a = a.size * (a.files.len() as u64 - 1);
        let wasted_b = b.size * (b.files.len() as u64 - 1);
        wasted_b.cmp(&wasted_a)
    });

    Ok(result)
}

/// Compute BLAKE3 hash of a file using buffered reading (A4-07: replaced MD5).
fn compute_file_hash(path: &Path) -> Result<String, std::io::Error> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

// ─── Command 11b: filter_existing_local_paths ───────────────────────────────

const MAX_EXISTENCE_CHECK_PATHS: usize = 100_000;

/// Per-path verification status returned by `filter_existing_local_paths` (#347).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum LocalPathCheckStatus {
    /// Regular file still exists on disk with its current byte size.
    Present { path: String, size: u64 },
    /// File disappeared or ceased to be a regular file (directory, symlink).
    Missing { path: String },
    /// Metadata could not be read due to an error other than NotFound or
    /// NotADirectory (for example PermissionDenied); kept unverified in UI.
    Unverified { path: String },
}

fn check_local_paths_with<F>(
    paths: Vec<String>,
    mut stat_file_size: F,
) -> Result<Vec<LocalPathCheckStatus>, String>
where
    F: FnMut(&Path) -> std::io::Result<Option<u64>>,
{
    if paths.len() > MAX_EXISTENCE_CHECK_PATHS {
        return Err(format!(
            "Too many paths to verify (max {})",
            MAX_EXISTENCE_CHECK_PATHS
        ));
    }
    let mut statuses = Vec::with_capacity(paths.len());
    for path in paths {
        validate_path(&path)?;
        // Match `find_duplicate_files` (`follow_links(false)` + `is_file()`):
        // mark absent or non-regular paths as Missing, return current size for
        // regular files, and mark transient/permission errors as Unverified so
        // the caller neither drops them nor reports them as verified.
        let status = match stat_file_size(Path::new(&path)) {
            Ok(Some(size)) => LocalPathCheckStatus::Present { path, size },
            Ok(None) => LocalPathCheckStatus::Missing { path },
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                LocalPathCheckStatus::Missing { path }
            }
            Err(_) => LocalPathCheckStatus::Unverified { path },
        };
        statuses.push(status);
    }
    Ok(statuses)
}

fn check_local_paths_sync(paths: Vec<String>) -> Result<Vec<LocalPathCheckStatus>, String> {
    check_local_paths_with(paths, |p| {
        let meta = std::fs::symlink_metadata(p)?;
        Ok(meta.is_file().then_some(meta.len()))
    })
}

/// Checks a list of previously detected local duplicate file paths and returns
/// a per-path status (present with current byte size, missing, or unverified)
/// without re-walking or re-hashing the scanned folder (Discussion #347).
#[tauri::command]
pub async fn filter_existing_local_paths(
    paths: Vec<String>,
) -> Result<Vec<LocalPathCheckStatus>, String> {
    tokio::task::spawn_blocking(move || check_local_paths_sync(paths))
        .await
        .map_err(|e| format!("Path existence check task failed: {}", e))?
}

// ─── Structs (Disk Usage) ───────────────────────────────────────────────────

/// A node in the disk usage tree representing a file or directory.
#[derive(Serialize, Clone)]
pub struct DiskUsageNode {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
    pub children: Option<Vec<DiskUsageNode>>,
}

// ─── Command 12: scan_disk_usage ────────────────────────────────────────────

/// Scans a directory and returns a tree structure with sizes for treemap visualization.
/// max_depth limits recursion (default 3). Children sorted by size descending, capped at 50 per level.
#[tauri::command]
pub async fn scan_disk_usage(
    path: String,
    max_depth: Option<u32>,
    max_entries: Option<u32>,
    max_duration_secs: Option<u64>,
) -> Result<DiskUsageNode, String> {
    validate_path(&path)?;

    let path_ref = Path::new(&path);
    if !path_ref.is_dir() {
        return Err("Path is not a directory".to_string());
    }

    // AF-RUST-H04: Cap max_depth to prevent unbounded recursion
    let depth = max_depth.unwrap_or(3).min(50);
    let start = std::time::Instant::now();
    let max_dur = std::time::Duration::from_secs(max_duration_secs.unwrap_or(30));
    let max_ent = max_entries.unwrap_or(10000) as usize;
    let entry_count = std::sync::atomic::AtomicUsize::new(0);
    let node = build_usage_tree(path_ref, depth, &start, &max_dur, max_ent, &entry_count)?;
    Ok(node)
}

/// Recursively builds a disk usage tree with depth limiting and safety bounds.
fn build_usage_tree(
    path: &Path,
    remaining_depth: u32,
    start: &std::time::Instant,
    max_dur: &std::time::Duration,
    max_ent: usize,
    entry_count: &std::sync::atomic::AtomicUsize,
) -> Result<DiskUsageNode, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string());

    let metadata =
        std::fs::symlink_metadata(path).map_err(|_| "Failed to read file metadata".to_string())?;

    if !metadata.is_dir() {
        return Ok(DiskUsageNode {
            name,
            path: path.to_string_lossy().to_string(),
            size: metadata.len(),
            is_dir: false,
            children: None,
        });
    }

    if remaining_depth == 0 {
        // At max depth, just calculate total size without building children
        // AF-RUST-H04: Add max_depth and entry limit to prevent resource exhaustion
        let mut total: u64 = 0;
        let mut leaf_count: u64 = 0;
        const MAX_LEAF_ENTRIES: u64 = 500_000;
        for entry in walkdir::WalkDir::new(path)
            .follow_links(false)
            .max_depth(50)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            leaf_count += 1;
            let global = entry_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if leaf_count > MAX_LEAF_ENTRIES || global >= max_ent || start.elapsed() > *max_dur {
                break;
            }
            if entry.file_type().is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        return Ok(DiskUsageNode {
            name,
            path: path.to_string_lossy().to_string(),
            size: total,
            is_dir: true,
            children: None,
        });
    }

    let entries = std::fs::read_dir(path).map_err(|_| "Failed to read directory".to_string())?;

    let mut children: Vec<DiskUsageNode> = Vec::new();

    for entry in entries.filter_map(|e| e.ok()) {
        let global = entry_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if global >= max_ent || start.elapsed() > *max_dur {
            break;
        }
        let child_path = entry.path();
        // Skip symlinks to avoid cycles
        if let Ok(m) = std::fs::symlink_metadata(&child_path) {
            if m.file_type().is_symlink() {
                continue;
            }
        }
        match build_usage_tree(
            &child_path,
            remaining_depth - 1,
            start,
            max_dur,
            max_ent,
            entry_count,
        ) {
            Ok(node) => children.push(node),
            Err(_) => continue, // Skip permission errors etc.
        }
    }

    // Sort by size descending, keep top 50
    children.sort_by_key(|b| std::cmp::Reverse(b.size));
    children.truncate(50);

    let total_size: u64 = children.iter().map(|c| c.size).sum();

    Ok(DiskUsageNode {
        name,
        path: path.to_string_lossy().to_string(),
        size: total_size,
        is_dir: true,
        children: Some(children),
    })
}

// ─── Volume change detection ─────────────────────────────────────────────────

/// Cached hash of last known mount state. Used by `volumes_changed` to detect
/// changes without spawning subprocesses or querying disk space.
#[cfg(target_os = "linux")]
static LAST_MOUNTS_HASH: LazyLock<Mutex<u64>> = LazyLock::new(|| Mutex::new(0));

/// DJB2 hash function: fast, deterministic, no crypto needed.
#[cfg(target_os = "linux")]
fn djb2_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 5381;
    for &b in bytes {
        hash = hash.wrapping_mul(33).wrapping_add(b as u64);
    }
    hash
}

/// Returns true if mounted volumes have changed since the last call.
///
/// Uses a fast hash of `/proc/mounts` content combined with the GVFS directory
/// listing to detect changes without spawning subprocesses or doing disk space
/// queries. The frontend polls this cheaply and only performs a full volume
/// refresh when it returns true.
///
/// `async` because of the GVFS half. `/proc/mounts` is a kernel file and always
/// answers, but `/run/user/N/gvfs` is a FUSE mount served by a userspace daemon:
/// listing it goes out to `gvfsd`, and if a network share behind it has gone
/// unreachable the `readdir` blocks until that share's own timeout. The frontend
/// polls this every 30 seconds, so on a sync command that is a periodic freeze
/// of the GTK thread, arriving on its own with no user action to blame it on.
#[cfg(target_os = "linux")]
#[tauri::command]
pub async fn volumes_changed() -> bool {
    tokio::task::spawn_blocking(volumes_changed_blocking)
        .await
        .unwrap_or_else(|err| {
            warn!("volumes_changed blocking task failed: {err}");
            true // same fallback as an unreadable /proc/mounts: assume changed
        })
}

#[cfg(target_os = "linux")]
fn volumes_changed_blocking() -> bool {
    let content = match std::fs::read_to_string("/proc/mounts") {
        Ok(c) => c,
        Err(_) => return true, // On error, assume changed
    };

    // Also check GVFS directory listing for network mounts
    let gvfs_listing = if let Some(uid) = get_current_uid() {
        let gvfs_dir = format!("/run/user/{}/gvfs", uid);
        std::fs::read_dir(&gvfs_dir)
            .ok()
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default()
    } else {
        String::new()
    };

    let combined = format!("{}{}", content, gvfs_listing);
    let hash = djb2_hash(combined.as_bytes());

    let mut last = LAST_MOUNTS_HASH.lock().unwrap_or_else(|e| e.into_inner());
    if *last == hash {
        false
    } else {
        *last = hash;
        true
    }
}

/// Cached logical drive bitmask from the last `volumes_changed` call on Windows.
/// Bit N set means drive letter `'A' + N` is present (`GetLogicalDrives`).
#[cfg(target_os = "windows")]
static LAST_DRIVE_MASK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Returns true if the set of logical drive letters changed since the last call.
///
/// Compares the `GetLogicalDrives` bitmask (cheap kernel query) so the 30s frontend
/// poll only triggers a full volume refresh when a drive was inserted or removed.
/// Label renames without a mask change are rare and are still covered by the
/// real-time `WM_DEVICECHANGE` watcher emit and the focus-refetch safety net.
/// First call with a non-zero mask reports changed (same pattern as Linux hash at 0).
///
/// `GetLogicalDrives` is a cheap in-kernel bitmask and needs no blocking pool,
/// but the command is `async` anyway so the three platform variants present the
/// same surface: one of them (Linux) must be off the main thread, and a command
/// whose asyncness depends on the target is a trap for the next reader.
#[cfg(target_os = "windows")]
#[tauri::command]
pub async fn volumes_changed() -> bool {
    use std::sync::atomic::Ordering;
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;

    // SAFETY: GetLogicalDrives takes no arguments and has no pointer preconditions;
    // its plain u32 bitmask result is consumed by value below.
    let mask = unsafe { GetLogicalDrives() };
    let last = LAST_DRIVE_MASK.swap(mask, Ordering::SeqCst);
    last != mask
}

/// Non-Linux, non-Windows platforms always report changed (poll full refresh).
/// `async` to match the other two variants; see the Windows one for why.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[tauri::command]
pub async fn volumes_changed() -> bool {
    true
}

// ─── Mount watcher (event-driven, replaces 5s setInterval) ──────────────────

/// Start a background thread that watches for mount/volume table changes and
/// emits a `volumes-changed` Tauri event so the frontend can react immediately
/// instead of waiting on the 30s poll fallback.
///
/// - Linux: `poll()` on `/proc/mounts` + `inotify` on GVFS
/// - Windows: hidden message window handling `WM_DEVICECHANGE` (volume arrival/removal)
/// - Other platforms: no-op (frontend poll + focus refetch remain the safety net)
#[cfg(target_os = "linux")]
pub fn start_mount_watcher(app_handle: tauri::AppHandle) {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::fd::AsRawFd;

    std::thread::Builder::new()
        .name("mount-watcher".to_string())
        .spawn(move || {
            // Open /proc/mounts: poll() returns POLLPRI|POLLERR on mount table changes
            let mut mounts_file = match std::fs::File::open("/proc/mounts") {
                Ok(f) => f,
                Err(e) => {
                    warn!("mount-watcher: {}", mount_table_error(&e, in_snap()));
                    return;
                }
            };

            // Initial read to establish baseline (required before first poll)
            let mut buf = String::new();
            let _ = mounts_file.read_to_string(&mut buf);

            // Set up inotify for GVFS directory changes (network mounts via Nautilus/gio)
            let gvfs_dir = get_current_uid()
                .map(|uid| format!("/run/user/{}/gvfs", uid))
                .unwrap_or_default();

            // SAFETY: inotify_init1 with IN_NONBLOCK|IN_CLOEXEC creates a non-blocking fd
            // that is automatically closed on exec. Returns -1 on failure (checked below).
            let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if inotify_fd >= 0 && !gvfs_dir.is_empty() {
                if let Ok(c_path) = std::ffi::CString::new(gvfs_dir.as_str()) {
                    // SAFETY: inotify_fd is valid (checked >= 0), c_path is NUL-terminated
                    unsafe {
                        libc::inotify_add_watch(
                            inotify_fd,
                            c_path.as_ptr(),
                            libc::IN_CREATE
                                | libc::IN_DELETE
                                | libc::IN_MOVED_FROM
                                | libc::IN_MOVED_TO,
                        );
                    }
                }
            }

            let mounts_fd = mounts_file.as_raw_fd();

            loop {
                // Build pollfd array: /proc/mounts + optional inotify
                let mut fds = [
                    libc::pollfd {
                        fd: mounts_fd,
                        events: libc::POLLPRI | libc::POLLERR,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: inotify_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let nfds: libc::nfds_t = if inotify_fd >= 0 { 2 } else { 1 };

                // SAFETY: fds is a live initialized pollfd array and nfds is 1 or 2
                // matching inotify_fd, so poll accesses only initialized entries.
                let ret = unsafe { libc::poll(fds.as_mut_ptr(), nfds, -1) };

                if ret < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue; // EINTR: retry
                    }
                    error!("mount-watcher poll error: {}", err);
                    break;
                }
                if ret == 0 {
                    continue; // Spurious wakeup
                }

                // /proc/mounts changed: seek to 0 and re-read to reset the event
                if fds[0].revents != 0 {
                    let _ = mounts_file.seek(SeekFrom::Start(0));
                    buf.clear();
                    let _ = mounts_file.read_to_string(&mut buf);
                }

                // Drain inotify events (GVFS directory changed)
                if inotify_fd >= 0 && fds[1].revents != 0 {
                    let mut event_buf = [0u8; 4096];
                    // SAFETY: this drain runs only when inotify_fd is non-negative;
                    // event_buf is a live writable buffer passed with its exact length.
                    while unsafe {
                        libc::read(
                            inotify_fd,
                            event_buf.as_mut_ptr() as *mut libc::c_void,
                            event_buf.len(),
                        )
                    } > 0
                    {}
                }

                // Debounce: wait 300ms for rapid mount events to settle
                std::thread::sleep(std::time::Duration::from_millis(300));

                // Emit event to frontend
                let _ = app_handle.emit("volumes-changed", ());
            }

            // Cleanup
            if inotify_fd >= 0 {
                // SAFETY: inotify_fd was checked non-negative and is the fd from
                // inotify_init1, not closed anywhere else before this point.
                unsafe {
                    libc::close(inotify_fd);
                }
            }

            info!("mount-watcher thread exited");
        })
        .ok();
}

// ─── Windows mount watcher (WM_DEVICECHANGE) ────────────────────────────────

/// Win32 dbt.h constants (avoid Win32_Devices_* feature thrash for three values).
#[cfg(target_os = "windows")]
const DBT_DEVICEARRIVAL: usize = 0x8000;
#[cfg(target_os = "windows")]
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
#[cfg(target_os = "windows")]
const DBT_DEVTYP_VOLUME: u32 = 0x0000_0002;
/// ERROR_CLASS_ALREADY_EXISTS (winerror.h) -- class still usable for CreateWindow.
#[cfg(target_os = "windows")]
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;

/// Minimal DEV_BROADCAST_HDR for filtering volume device-change events.
#[cfg(target_os = "windows")]
#[repr(C)]
struct DevBroadcastHdr {
    dbch_size: u32,
    dbch_devicetype: u32,
    dbch_reserved: u32,
}

/// AppHandle for the Windows mount-watcher WndProc -> emit path.
/// Set once when the watcher thread starts; never cleared (process lifetime).
#[cfg(target_os = "windows")]
static WIN_MOUNT_WATCHER_APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

/// Coalesce rapid WM_DEVICECHANGE bursts into a single delayed emit (mirrors Linux 300ms).
#[cfg(target_os = "windows")]
static WIN_MOUNT_DEBOUNCE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Schedule a debounced `volumes-changed` emit from the Windows device-change path.
#[cfg(target_os = "windows")]
fn schedule_windows_volumes_changed() {
    use std::sync::atomic::Ordering;

    // If a debounce is already pending, drop this event; the pending emit will
    // re-list after the settle window and pick up the final drive mask.
    if WIN_MOUNT_DEBOUNCE.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("mount-watcher-debounce".to_string())
        .spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            WIN_MOUNT_DEBOUNCE.store(false, Ordering::SeqCst);
            if let Some(app) = WIN_MOUNT_WATCHER_APP.get() {
                let _ = app.emit("volumes-changed", ());
            }
        })
        .ok();
}

/// WndProc for the hidden mount-watcher window. Emits on volume arrival/removal.
#[cfg(target_os = "windows")]
unsafe extern "system" fn mount_watcher_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_DEVICECHANGE};

    if msg == WM_DEVICECHANGE {
        let event = wparam.0;
        if event == DBT_DEVICEARRIVAL || event == DBT_DEVICEREMOVECOMPLETE {
            // Prefer volume-only events; if the header is missing, emit anyway
            // (list_mounted_volumes is cheap and the 300ms debounce coalesces noise).
            let is_volume = if lparam.0 == 0 {
                true
            } else {
                // SAFETY: lParam is a DEV_BROADCAST_HDR* for arrival/removecomplete
                // when non-null (MSDN WM_DEVICECHANGE).
                let hdr = &*(lparam.0 as *const DevBroadcastHdr);
                hdr.dbch_devicetype == DBT_DEVTYP_VOLUME
            };
            if is_volume {
                schedule_windows_volumes_changed();
            }
        }
        // TRUE acknowledges the notification; irrelevant for arrival/remove but harmless.
        return LRESULT(1);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Start a background thread with a hidden top-level window that receives
/// `WM_DEVICECHANGE` broadcasts for volume arrival/removal and emits
/// `volumes-changed` (debounced 300ms). Message-only windows do NOT receive
/// system device-change broadcasts, so this uses a zero-size tool window.
///
/// Frontend 30s poll + focus refetch remain as safety nets.
#[cfg(target_os = "windows")]
pub fn start_mount_watcher(app_handle: tauri::AppHandle) {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, RegisterClassExW, TranslateMessage,
        CS_HREDRAW, CS_VREDRAW, HMENU, MSG, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_POPUP,
    };

    if WIN_MOUNT_WATCHER_APP.set(app_handle).is_err() {
        // Already running (e.g. setup called twice); keep the first handle.
        warn!("mount-watcher: Windows watcher already started");
        return;
    }

    std::thread::Builder::new()
        .name("mount-watcher".to_string())
        .spawn(move || {
            // SAFETY: None requests the current process module, so there is no
            // caller pointer to validate; the returned Result is matched below.
            let hinstance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
                Ok(h) => h.into(),
                Err(e) => {
                    warn!(
                        "mount-watcher: GetModuleHandleW failed: {}; frontend poll remains",
                        e
                    );
                    return;
                }
            };

            let class_name = w!("AeroFTPMountWatcher");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(mount_watcher_wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: Default::default(),
                hCursor: Default::default(),
                hbrBackground: Default::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: class_name,
                hIconSm: Default::default(),
            };

            // SAFETY: wc points at valid WNDCLASSEXW for the duration of the call.
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom == 0 {
                // SAFETY: GetLastError takes no arguments and only reads this thread's last-error value, set by the failed RegisterClassExW above.
                let err = unsafe { GetLastError() };
                // Class may already exist after a hot-reload; CreateWindow can still use it.
                if err.0 != ERROR_CLASS_ALREADY_EXISTS {
                    warn!(
                        "mount-watcher: RegisterClassExW failed (win32 {}); frontend poll remains",
                        err.0
                    );
                    return;
                }
            }

            // Hidden top-level tool window: receives WM_DEVICECHANGE broadcasts.
            // Zero size, no activate, not on the taskbar. Do not ShowWindow.
            // SAFETY: class registered (or already existed); null parent = top-level.
            let hwnd = match unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class_name,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    HWND::default(),
                    HMENU::default(),
                    hinstance,
                    None,
                )
            } {
                Ok(h) if !h.is_invalid() => h,
                Ok(_) => {
                    warn!(
                        "mount-watcher: CreateWindowExW returned null HWND; frontend poll remains"
                    );
                    return;
                }
                Err(e) => {
                    warn!(
                        "mount-watcher: CreateWindowExW failed: {}; frontend poll remains",
                        e
                    );
                    return;
                }
            };

            // Keep the HWND alive for the message loop (system owns the window object).
            let _hwnd = hwnd;
            info!("mount-watcher: Windows WM_DEVICECHANGE watcher started");

            let mut msg = MSG::default();
            loop {
                // SAFETY: msg is a valid writable MSG; filter range 0..0 = all messages.
                let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if ret.0 == 0 {
                    // WM_QUIT
                    break;
                }
                if ret.0 == -1 {
                    warn!("mount-watcher: GetMessageW error; exiting watcher thread");
                    break;
                }
                // SAFETY: msg is the live MSG that GetMessageW just filled in this
                // loop iteration, so both calls read a valid message struct.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            info!("mount-watcher thread exited");
        })
        .ok();
}

/// macOS and other non-Linux/non-Windows targets: no real-time watcher yet.
/// Frontend 30s poll + focus refetch remain the path.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn start_mount_watcher(_app_handle: tauri::AppHandle) {
    // No-op: rely on frontend polling fallback
}

#[cfg(test)]
mod main_thread_tests {
    use super::*;

    /// `list_subdirectories` must never run on the main thread.
    ///
    /// A synchronous `#[tauri::command]` is dispatched on the main thread, which
    /// on Linux is the GTK thread. This command takes its path from the
    /// frontend and walks it with `read_dir` plus a `stat` per entry plus
    /// another `read_dir` per subdirectory, none of it bounded by anything we
    /// control: on a network mount whose server has gone, that is the whole
    /// window frozen for the mount's own timeout.
    ///
    /// The pin is `block_on`, and it acts at **compile time**: `block_on` takes
    /// a future, so turning the command back into a `pub fn` stops this test
    /// building (E0277) instead of failing an assertion somebody can delete.
    /// What it asserts on top of that is the other half: the wrapper returns
    /// what the blocking body computed, it does not quietly change the answer.
    #[test]
    fn list_subdirectories_stays_off_the_main_thread() {
        let base = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(base.path().join("beta")).expect("mkdir beta");
        std::fs::create_dir(base.path().join("alpha")).expect("mkdir alpha");
        std::fs::write(base.path().join("not-a-dir.txt"), b"x").expect("write file");
        let path = base.path().to_string_lossy().to_string();

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let from_command = rt
            .block_on(list_subdirectories(path.clone()))
            .expect("command should list the temp dir");

        let names: Vec<&str> = from_command.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["alpha", "beta"],
            "only directories, sorted case-insensitively"
        );
        assert_eq!(
            from_command,
            list_subdirectories_blocking(path).expect("blocking body"),
            "the async wrapper must report what the blocking body computed"
        );
    }

    /// The error path has to survive the move onto the blocking pool too:
    /// a missing path is still a plain error, not a task failure.
    #[test]
    fn list_subdirectories_still_rejects_a_path_that_is_not_there() {
        let base = tempfile::tempdir().expect("temp dir");
        let missing = base.path().join("nope").to_string_lossy().to_string();

        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        let err = rt
            .block_on(list_subdirectories(missing))
            .expect_err("a path that does not exist must be an error");
        assert_eq!(err, "Path does not exist");
    }

    /// Same pin for the volume poll: the frontend runs it every 30 seconds, so
    /// a synchronous version would freeze the GTK thread on a schedule, with no
    /// user action to attribute it to.
    #[test]
    fn volumes_changed_stays_off_the_main_thread() {
        let rt = tokio::runtime::Runtime::new().expect("test runtime");
        // First call primes the cached state, the second must agree with it.
        let _ = rt.block_on(volumes_changed());
        let second = rt.block_on(volumes_changed());
        #[cfg(target_os = "linux")]
        assert!(
            !second,
            "nothing mounted between the two calls, so the poll must report no change"
        );
        #[cfg(not(target_os = "linux"))]
        let _ = second;
    }

    /// Ehud, #347 (2026-08-03): Properties showed read-only and hidden but
    /// could not change them, unlike File Explorer.
    ///
    /// The trap this pins is the shortcut that was NOT taken.
    /// `std::fs::Permissions::set_readonly(false)` is the obvious call and it
    /// sets group and other write as well, so clearing the flag on a private
    /// 0o600 file would hand it to every account on the machine. Only the owner
    /// write bit may move, in either direction, and the rest of the mode has to
    /// come back untouched.
    #[cfg(unix)]
    #[tokio::test]
    async fn clearing_read_only_does_not_widen_the_other_write_bits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("secret.txt");
        std::fs::write(&file, b"x").expect("write");
        // Deliberately private, and deliberately not 0o644: a mode the naive
        // implementation would destroy.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let path = file.to_string_lossy().to_string();

        let marked = set_local_file_attributes(path.clone(), Some(true), None)
            .await
            .expect("marking read-only must succeed");
        assert_eq!(marked.is_readonly, Some(true));
        let mode = std::fs::metadata(&file).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o400, "only the owner write bit may be cleared");

        let restored = set_local_file_attributes(path, Some(false), None)
            .await
            .expect("clearing read-only must succeed");
        assert_eq!(restored.is_readonly, Some(false));
        let mode = std::fs::metadata(&file).expect("stat").permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "clearing read-only must restore the owner bit and nothing else: {mode:o}"
        );
    }

    /// A symlink's own st_mode is always 0o777, and `chmod(2)` follows the link.
    /// Applying the owner-bit arithmetic to a link therefore wrote 0o577 (or
    /// 0o777) onto whatever it pointed at, which is how ticking a checkbox on a
    /// convenience link to a private key handed that key to group and other.
    /// The sibling test above pins the regular-file arithmetic and passed
    /// throughout, which is exactly why this case shipped unnoticed: refuse the
    /// link, and leave the target's mode alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_never_chmods_what_it_points_at() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("id_rsa");
        std::fs::write(&real, b"KEY").expect("write");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let link_path = link.to_string_lossy().to_string();

        for ro in [true, false] {
            let err = set_local_file_attributes(link_path.clone(), Some(ro), None)
                .await
                .expect_err("a symlink must not be chmod'ed through");
            assert!(
                err.contains("symbolic link"),
                "the refusal must say why and name the target, got: {err}"
            );
        }

        let mode = std::fs::metadata(&real).expect("stat").permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "the symlink target's mode must be untouched: {mode:o}"
        );
        // The link itself is untouched too: nothing was written anywhere.
        let link_mode = std::fs::symlink_metadata(&link)
            .expect("lstat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(link_mode, 0o777, "the link's own mode must be untouched");
    }

    /// A file the owner cannot READ is still a file the owner may chmod: chmod
    /// needs ownership, not readability. The no-follow descriptor does need read
    /// permission, so without a fallback the hardening would newly refuse the
    /// exact private modes (0o200, 0o000) this toggle exists to manage.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_owned_but_unreadable_file_can_still_be_toggled() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("write-only");
        std::fs::write(&file, b"x").expect("write");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).expect("chmod");
        let path = file.to_string_lossy().to_string();

        let marked = set_local_file_attributes(path, Some(true), None)
            .await
            .expect("an owned file must stay toggleable even when unreadable");
        assert_eq!(marked.is_readonly, Some(true));
        let mode = std::fs::metadata(&file).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o000, "only the owner write bit may move: {mode:o}");
    }

    /// On Unix "hidden" is the leading dot in the NAME, so honouring the toggle
    /// would mean renaming the file behind a checkbox. The command refuses and
    /// says why, and the capability probe tells the dialog not to offer it, so
    /// the refusal is something the user never has to walk into.
    #[cfg(unix)]
    #[tokio::test]
    async fn hidden_is_refused_where_it_is_a_name_rather_than_an_attribute() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("visible.txt");
        std::fs::write(&file, b"x").expect("write");

        let err = set_local_file_attributes(file.to_string_lossy().to_string(), None, Some(true))
            .await
            .expect_err("a rename must not happen behind a hidden checkbox");
        assert!(
            err.contains("rename"),
            "the refusal must point at the rename that would be needed: {err}"
        );
        assert!(file.exists(), "the file must not have been renamed");
        assert!(!hidden_attribute_is_toggleable());
    }

    /// Asking for nothing changes nothing, and still answers with the current
    /// truth: the dialog uses the same call to refresh after an edit elsewhere.
    #[tokio::test]
    async fn a_request_with_no_attributes_is_a_plain_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("untouched.txt");
        std::fs::write(&file, b"hello").expect("write");

        let props = set_local_file_attributes(file.to_string_lossy().to_string(), None, None)
            .await
            .expect("a no-op must still read");
        assert_eq!(props.size, 5);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod local_path_refused_tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn only_a_refused_mount_location_in_a_snap_names_the_plug() {
        let denied = Error::from(ErrorKind::PermissionDenied);
        for path in ["/media/u/Data", "/run/media/u/Data", "/mnt/data"] {
            let message = refused_message(Path::new(path), &denied, true);
            assert!(
                message.contains("snap connect aeroftp:removable-media"),
                "{message}"
            );
            assert!(
                message.contains("check the directory permissions"),
                "{message}"
            );
        }
        for (path, kind, snap) in [
            ("/media/u/Data", ErrorKind::PermissionDenied, false),
            ("/home/u/secret", ErrorKind::PermissionDenied, true),
            ("/media/u/Data", ErrorKind::Other, true),
            ("/mediafiles", ErrorKind::PermissionDenied, true),
        ] {
            let message = refused_message(Path::new(path), &Error::from(kind), snap);
            assert!(message.starts_with("Failed to read directory"), "{message}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod mount_table_error_tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn a_snap_refused_the_mount_table_is_told_which_plug_to_connect() {
        let msg = mount_table_error(&Error::from(ErrorKind::PermissionDenied), true);
        assert!(msg.starts_with(MOUNT_OBSERVE_NOT_CONNECTED), "{msg}");
        assert!(msg.contains("snap connect aeroftp:mount-observe"), "{msg}");
    }

    #[test]
    fn a_refusal_outside_a_snap_or_another_error_is_not_blamed_on_the_plug() {
        for (kind, in_snap) in [
            (ErrorKind::PermissionDenied, false),
            (ErrorKind::NotFound, true),
            (ErrorKind::Other, true),
        ] {
            let msg = mount_table_error(&Error::from(kind), in_snap);
            assert!(
                !msg.contains(MOUNT_OBSERVE_NOT_CONNECTED),
                "{kind:?} {in_snap}: {msg}"
            );
            assert!(msg.starts_with("Failed to read /proc/mounts"), "{msg}");
        }
    }
}

#[cfg(test)]
mod instant_offset_tests {
    use super::*;

    /// The frontend formats these with `new Date(...)`, which reads a
    /// date-time with no offset as LOCAL time. An instant written as UTC
    /// without its `Z` therefore showed shifted by the UTC offset (the
    /// AeroFile trash "Deleted" column read 05:50 for a file trashed at 07:50
    /// CEST). Every instant the backend hands out must say which zone it is in.
    #[test]
    fn utc_instant_carries_its_offset() {
        assert_eq!(utc_instant(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        let text = utc_instant(1_792_130_000).expect("in range");
        let parsed = chrono::DateTime::parse_from_rfc3339(&text).expect("RFC 3339");
        assert_eq!(parsed.timestamp(), 1_792_130_000);
    }

    #[test]
    fn file_properties_times_are_the_file_times_in_any_zone() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"data").expect("write");
        let meta = std::fs::metadata(&file).expect("metadata");
        let secs = |t: std::io::Result<std::time::SystemTime>| {
            t.ok()
                .map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64)
        };
        let props =
            tauri::async_runtime::block_on(get_file_properties(file.to_string_lossy().to_string()))
                .expect("properties");
        let instant = |s: &Option<String>| {
            s.as_deref().map(|s| {
                chrono::DateTime::parse_from_rfc3339(s)
                    .unwrap_or_else(|e| panic!("{s} is not RFC 3339 with an offset: {e}"))
                    .timestamp()
            })
        };
        assert_eq!(instant(&props.modified), secs(meta.modified()));
        assert_eq!(instant(&props.accessed), secs(meta.accessed()));
        assert_eq!(instant(&props.created), secs(meta.created()));
    }

    #[test]
    fn filter_existing_paths_keeps_present_files_and_drops_deleted_ones() {
        let dir = tempfile::tempdir().expect("temp dir");
        let kept = dir.path().join("kept.png");
        let deleted = dir.path().join("deleted.png");
        let subdir = dir.path().join("now_a_dir");
        std::fs::write(&kept, b"image-bytes").expect("write kept");
        std::fs::write(&deleted, b"image-bytes").expect("write deleted");
        std::fs::remove_file(&deleted).expect("remove deleted");
        std::fs::create_dir(&subdir).expect("mkdir");

        let kept_str = kept.to_string_lossy().to_string();
        let deleted_str = deleted.to_string_lossy().to_string();
        let subdir_str = subdir.to_string_lossy().to_string();
        let inputs = vec![kept_str.clone(), deleted_str.clone(), subdir_str.clone()];
        let expected = vec![
            LocalPathCheckStatus::Present {
                path: kept_str,
                size: 11,
            },
            LocalPathCheckStatus::Missing { path: deleted_str },
            LocalPathCheckStatus::Missing { path: subdir_str },
        ];

        let result = check_local_paths_sync(inputs).expect("check");
        assert_eq!(result, expected);

        #[cfg(unix)]
        {
            let link = dir.path().join("symlink.png");
            std::os::unix::fs::symlink(&kept, &link).expect("symlink");
            let link_str = link.to_string_lossy().to_string();
            let link_result = check_local_paths_sync(vec![link_str.clone()]).expect("check");
            assert_eq!(
                link_result,
                vec![LocalPathCheckStatus::Missing { path: link_str }]
            );
        }
    }

    #[test]
    fn filter_existing_paths_marks_permission_denied_as_unverified() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ok_path = dir.path().join("ok.png").to_string_lossy().to_string();
        let denied_path = dir.path().join("denied.png").to_string_lossy().to_string();
        let missing_path = dir.path().join("gone.png").to_string_lossy().to_string();

        let result = check_local_paths_with(
            vec![ok_path.clone(), denied_path.clone(), missing_path.clone()],
            |p| {
                if p.ends_with("ok.png") {
                    Ok(Some(4096))
                } else if p.ends_with("denied.png") {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "denied",
                    ))
                } else {
                    Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
                }
            },
        )
        .expect("check");

        assert_eq!(
            result,
            vec![
                LocalPathCheckStatus::Present {
                    path: ok_path,
                    size: 4096,
                },
                LocalPathCheckStatus::Unverified { path: denied_path },
                LocalPathCheckStatus::Missing { path: missing_path },
            ]
        );
    }

    #[test]
    fn filter_existing_paths_rejects_relative_and_traversal_paths() {
        assert!(check_local_paths_sync(vec!["relative/file.txt".into()]).is_err());
        let dir = tempfile::tempdir().expect("temp dir");
        let traversal = format!("{}/../escape.txt", dir.path().display());
        assert!(check_local_paths_sync(vec![traversal]).is_err());
    }

    #[test]
    fn duplicate_scan_progress_serializes_byte_progress_fields() {
        let payload = DuplicateScanProgress {
            scan_id: "scan-1".into(),
            phase: "analyze".into(),
            files_scanned: 1931,
            dirs_scanned: 6,
            bytes_scanned: 428_300_000,
            max_depth: 2,
            files_processed: 1806,
            files_total: 1931,
            bytes_processed: 398_100_000,
            bytes_total: 428_300_000,
            files_skipped: 0,
            current_path: String::new(),
        };
        let json = serde_json::to_value(&payload).expect("serialize");
        assert_eq!(json["bytes_processed"], 398_100_000u64);
        assert_eq!(json["bytes_total"], 428_300_000u64);
        assert_eq!(json["files_processed"], 1806u64);
        assert_eq!(json["files_total"], 1931u64);
    }

    #[test]
    fn non_identical_byte_progress_reaches_total_across_skipped_files() {
        // Includes a 0-byte (below min_size) file and a 1 GiB (above the 256 MB
        // signature cap) video alongside normal images. The engine does not read
        // either skipped file, yet byte progress tracks how far through the
        // walked list analysis is and must land on the exact total at the end.
        let walked = vec![
            (PathBuf::from("/lib/empty.txt"), 0u64),
            (PathBuf::from("/lib/photo_a.jpg"), 4_000_000u64),
            (PathBuf::from("/lib/huge_movie.mkv"), 1_073_741_824u64),
            (PathBuf::from("/lib/photo_b.jpg"), 6_000_000u64),
        ];
        let prefix = walked_bytes_prefix(&walked);
        let total = *prefix.last().expect("non-empty prefix");
        assert_eq!(total, 1_083_741_824u64);
        assert_eq!(bytes_processed_for_count(&prefix, 0), 0);
        assert_eq!(bytes_processed_for_count(&prefix, 1), 0);
        assert_eq!(bytes_processed_for_count(&prefix, 2), 4_000_000);
        assert_eq!(bytes_processed_for_count(&prefix, 3), 1_077_741_824);
        assert_eq!(
            bytes_processed_for_count(&prefix, walked.len() as u64),
            total
        );
        assert_eq!(bytes_processed_for_count(&prefix, 999), total);
    }

    #[test]
    fn exact_hash_progress_advances_after_hash_completes_including_failures() {
        let mut size_groups = std::collections::HashMap::new();
        size_groups.insert(
            900_000_000u64,
            vec![
                PathBuf::from("/big/a.bin"),
                PathBuf::from("/big/b.bin"),
                PathBuf::from("/big/unreadable.bin"),
            ],
        );
        let expected_total_files = 3u64;
        let expected_total_bytes = 2_700_000_000u64;

        let reported = std::cell::Cell::new(None);
        let initial_tick_seen_before_first_hash = std::cell::Cell::new(false);
        let mut completed_files = 0u64;
        let mut completed_bytes = 0u64;
        let mut final_tick = None;

        let groups = hash_exact_size_groups(
            size_groups,
            u64::MAX,
            |path| {
                if completed_files == 0 {
                    // Forced 0 / total event must arrive before the first hash begins.
                    assert_eq!(
                        reported.get(),
                        Some((0, 0)),
                        "expected initial 0 / total tick before first hash"
                    );
                    initial_tick_seen_before_first_hash.set(true);
                }
                // At the moment each hash begins, reported progress must equal
                // only the files whose hash already finished, never the file
                // currently being read.
                assert_eq!(
                    reported.get(),
                    Some((completed_files, completed_bytes)),
                    "progress reported {} before its hash completed",
                    path.display()
                );
                completed_files += 1;
                completed_bytes += 900_000_000;
                if path.ends_with("unreadable.bin") {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "denied",
                    ))
                } else {
                    Ok("same-digest".to_string())
                }
            },
            |files_done, files_total, bytes_done, bytes_total, skipped, force| {
                assert_eq!(files_total, expected_total_files);
                assert_eq!(bytes_total, expected_total_bytes);
                assert_eq!(skipped, 0);
                reported.set(Some((files_done, bytes_done)));
                if force {
                    final_tick = Some((files_done, bytes_done));
                }
            },
        );

        assert!(initial_tick_seen_before_first_hash.get());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups["same-digest"].1.len(), 2);
        assert_eq!(
            final_tick,
            Some((expected_total_files, expected_total_bytes))
        );
    }

    #[test]
    fn exact_hash_progress_stops_at_io_budget_and_reports_skipped() {
        let mut size_groups = std::collections::HashMap::new();
        size_groups.insert(
            900_000_000u64,
            vec![
                PathBuf::from("/big/a.bin"),
                PathBuf::from("/big/b.bin"),
                PathBuf::from("/big/c.bin"),
            ],
        );

        let mut hash_calls = 0u64;
        let mut forced_ticks = Vec::new();

        let groups = hash_exact_size_groups(
            size_groups,
            2_000_000_000,
            |_path| {
                hash_calls += 1;
                Ok("same-digest".to_string())
            },
            |files_done, files_total, bytes_done, bytes_total, skipped, force| {
                if force {
                    forced_ticks.push((files_done, files_total, bytes_done, bytes_total, skipped));
                }
            },
        );

        assert_eq!(hash_calls, 2);
        assert_eq!(groups["same-digest"].1.len(), 2);
        // First forced tick is the initial 0 / total event; last forced tick
        // reports 2 processed, 1 skipped, 1.8 GB of 2.7 GB.
        assert_eq!(
            forced_ticks.first().copied(),
            Some((0, 3, 0, 2_700_000_000, 0))
        );
        assert_eq!(
            forced_ticks.last().copied(),
            Some((2, 3, 1_800_000_000, 2_700_000_000, 1))
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod volume_table_tests {
    use super::*;

    /// A snap's `/proc/mounts`, captured on L1 from inside aeroftp 4.2.5 (rev
    /// 230, `mount-observe` connected) with `snap run --shell aeroftp`. Of its
    /// 1090 lines, 1003 of the 1006 `squashfs` images and the Docker and
    /// `/run/credentials` lines are left out; all are dropped by the filters
    /// anyway. The old list showed 33 entries from it: the runtime binds, the
    /// host again under `/var/lib/snapd/hostfs` (its EFI partition among them),
    /// and the one external disk twice.
    const SNAP_TABLE: &str = r#"none / tmpfs rw,relatime,inode64 0 0
/dev/nvme2n1p2 /usr/lib/modules ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /usr/lib/firmware ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /usr/src ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /usr/local/share/fonts ext4 ro,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /usr/share/fonts ext4 ro,relatime,errors=remount-ro 0 0
tmpfs /usr/lib/x86_64-linux-gnu tmpfs rw,relatime,mode=755,inode64 0 0
tmpfs /usr/lib/x86_64-linux-gnu/libproxy tmpfs rw,relatime,mode=755,inode64 0 0
tmpfs /usr/share tmpfs rw,relatime,mode=755,inode64 0 0
/dev/nvme2n1p2 /usr/share/fonts ext4 ro,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /var/snap ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /var/snap/firefox/common/host-hunspell ext4 ro,noexec,noatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /var/lib/snapd ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /var/lib/snapd/hostfs ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /var/lib/snapd/hostfs ext4 rw,relatime,errors=remount-ro 0 0
tmpfs /var/lib/snapd/hostfs/run tmpfs rw,nosuid,nodev,noexec,relatime,size=6421940k,mode=755,inode64 0 0
tmpfs /var/lib/snapd/hostfs/run/snapd/ns tmpfs rw,nosuid,nodev,noexec,relatime,size=6421940k,mode=755,inode64 0 0
tmpfs /var/lib/snapd/hostfs/run/user/1002 tmpfs rw,nosuid,nodev,relatime,size=6421936k,nr_inodes=1605484,mode=700,uid=1002,gid=1002,inode64 0 0
gvfsd-fuse /var/lib/snapd/hostfs/run/user/1002/gvfs fuse.gvfsd-fuse rw,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
tmpfs /var/lib/snapd/hostfs/tmp tmpfs rw,nosuid,nodev,nr_inodes=1048576,inode64,usrquota 0 0
pCloud.AppImage /var/lib/snapd/hostfs/tmp/.mount_pCloudMEcHBI fuse.pCloud.AppImage ro,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
pCloud.AppImage /var/lib/snapd/hostfs/tmp/.mount_pCloudcLpoDN fuse.pCloud.AppImage ro,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
/dev/nvme0n1p2 /var/lib/snapd/hostfs/media/axpdev/DATI_EVO1 fuseblk rw,relatime,user_id=0,group_id=0,default_permissions,allow_other,blksize=4096 0 0
/dev/nvme2n1p2 /var/lib/snapd/hostfs/var/snap/firefox/common/host-hunspell ext4 ro,noexec,noatime,errors=remount-ro 0 0
/dev/nvme1n1p1 /var/lib/snapd/hostfs/boot/efi vfat rw,relatime,fmask=0077,dmask=0077,codepage=437,iocharset=iso8859-1,shortname=mixed,errors=remount-ro 0 0
pCloud.fs /var/lib/snapd/hostfs/home/axpdev/pCloudDrive fuse rw,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
/dev/nvme2n1p2 /var/tmp ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /var/log ext4 rw,relatime,errors=remount-ro 0 0
udev /dev devtmpfs rw,nosuid,relatime,size=32009580k,nr_inodes=8002395,mode=755,inode64 0 0
devpts /dev/pts devpts rw,nosuid,noexec,relatime,gid=5,mode=600,ptmxmode=000 0 0
devpts /dev/pts devpts rw,relatime,gid=5,mode=620,ptmxmode=666 0 0
tmpfs /dev/shm tmpfs rw,nosuid,nodev,inode64,usrquota 0 0
mqueue /dev/mqueue mqueue rw,nosuid,nodev,noexec,relatime 0 0
hugetlbfs /dev/hugepages hugetlbfs rw,nosuid,nodev,relatime,pagesize=2M 0 0
devpts /dev/ptmx devpts rw,relatime,gid=5,mode=620,ptmxmode=666 0 0
/dev/nvme2n1p2 /etc ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /home ext4 rw,relatime,errors=remount-ro 0 0
pCloud.fs /home/axpdev/pCloudDrive fuse rw,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
/dev/nvme2n1p2 /root ext4 rw,relatime,errors=remount-ro 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
systemd-1 /proc/sys/fs/binfmt_misc autofs rw,relatime,fd=40,pgrp=1,timeout=0,minproto=5,maxproto=5,direct,pipe_ino=12528 0 0
binfmt_misc /proc/sys/fs/binfmt_misc binfmt_misc rw,nosuid,nodev,noexec,relatime 0 0
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
securityfs /sys/kernel/security securityfs rw,nosuid,nodev,noexec,relatime 0 0
cgroup2 /sys/fs/cgroup cgroup2 rw,nosuid,nodev,noexec,relatime,nsdelegate,memory_recursiveprot,memory_hugetlb_accounting 0 0
none /sys/fs/pstore pstore rw,nosuid,nodev,noexec,relatime 0 0
efivarfs /sys/firmware/efi/efivars efivarfs rw,nosuid,nodev,noexec,relatime 0 0
bpf /sys/fs/bpf bpf rw,nosuid,nodev,noexec,relatime,mode=700 0 0
tracefs /sys/kernel/tracing tracefs rw,nosuid,nodev,noexec,relatime 0 0
debugfs /sys/kernel/debug debugfs rw,nosuid,nodev,noexec,relatime 0 0
configfs /sys/kernel/config configfs rw,nosuid,nodev,noexec,relatime 0 0
fusectl /sys/fs/fuse/connections fusectl rw,nosuid,nodev,noexec,relatime 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev,nr_inodes=1048576,inode64,usrquota 0 0
pCloud.AppImage /tmp/.mount_pCloudMEcHBI fuse.pCloud.AppImage ro,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
pCloud.AppImage /tmp/.mount_pCloudcLpoDN fuse.pCloud.AppImage ro,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev,nr_inodes=1048576,inode64,usrquota 0 0
tmpfs /tmp/.X11-unix tmpfs ro,nr_inodes=1048576,inode64,usrquota 0 0
tmpfs /run tmpfs rw,nosuid,nodev,noexec,relatime,size=6421940k,mode=755,inode64 0 0
tmpfs /run/snapd/ns tmpfs rw,nosuid,nodev,noexec,relatime,size=6421940k,mode=755,inode64 0 0
tmpfs /run/user/1002 tmpfs rw,nosuid,nodev,relatime,size=6421936k,nr_inodes=1605484,mode=700,uid=1002,gid=1002,inode64 0 0
gvfsd-fuse /run/user/1002/gvfs fuse.gvfsd-fuse rw,nosuid,nodev,relatime,user_id=1002,group_id=1002 0 0
tmpfs /run/netns tmpfs rw,nosuid,nodev,noexec,relatime,size=6421940k,mode=755,inode64 0 0
/dev/nvme2n1p2 /media ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme0n1p2 /media/axpdev/DATI_EVO1 fuseblk rw,relatime,user_id=0,group_id=0,default_permissions,allow_other,blksize=4096 0 0
/dev/nvme2n1p2 /mnt ext4 rw,relatime,errors=remount-ro 0 0
/dev/nvme2n1p2 /snap ext4 rw,relatime,errors=remount-ro 0 0
tmpfs /snap/aeroftp/230 tmpfs rw,relatime,mode=755,inode64 0 0
tmpfs /snap/aeroftp/230/gnome-platform/usr/lib/x86_64-linux-gnu tmpfs rw,relatime,mode=755,inode64 0 0
/dev/loop20 /boot squashfs ro,nodev,relatime,errors=continue,threads=single 0 0
/dev/loop20 /host squashfs ro,nodev,relatime,errors=continue,threads=single 0 0
/dev/loop20 /meta squashfs ro,nodev,relatime,errors=continue,threads=single 0 0
"#;

    fn points(listed: &[(&str, String, &str)]) -> Vec<String> {
        listed.iter().map(|(_, point, _)| point.clone()).collect()
    }

    #[test]
    fn a_snap_lists_only_the_host_mounts_it_shares_each_once() {
        let listed = listed_mounts(SNAP_TABLE, Some("/home/axpdev"));
        assert_eq!(
            listed,
            [
                ("pCloud.fs", "/home/axpdev/pCloudDrive".to_string(), "fuse"),
                (
                    "/dev/nvme0n1p2",
                    "/media/axpdev/DATI_EVO1".to_string(),
                    "fuseblk"
                ),
            ]
        );
        // The disk is still the ejectable removable volume it was.
        assert_eq!(
            classify_volume("/media/axpdev/DATI_EVO1", "fuseblk"),
            "removable"
        );
    }

    #[test]
    fn read_as_a_host_table_the_snap_table_shows_what_the_snap_listed() {
        // Without the snap filter the same table lists the runtime binds, the
        // host's EFI partition and the hostfs copies: the reported defect.
        let listed = points(&listed_mounts(SNAP_TABLE, None));
        for runtime in [
            "/etc",
            "/home",
            "/root",
            "/usr/lib/modules",
            "/usr/lib/firmware",
            "/usr/share/fonts",
            "/var/lib/snapd",
            "/var/lib/snapd/hostfs",
            "/media",
            "/mnt",
            "/snap",
        ] {
            assert!(
                listed.iter().any(|p| p == runtime),
                "{runtime} in {listed:?}"
            );
        }
        for copy in [
            "/var/lib/snapd/hostfs/boot/efi",
            "/var/lib/snapd/hostfs/media/axpdev/DATI_EVO1",
            "/var/lib/snapd/hostfs/home/axpdev/pCloudDrive",
        ] {
            assert!(listed.iter().any(|p| p == copy), "{copy} in {listed:?}");
        }
    }

    #[test]
    fn a_snap_keeps_no_home_mount_but_a_users_network_or_fuse_mount() {
        // A bind of the home partition is not a volume; an sshfs or rclone
        // mount the user made there is. Nothing outside the real home counts.
        assert!(!snap_shares_mount("/home/u/data", "ext4", "/home/u"));
        assert!(snap_shares_mount("/home/u/box", "fuse.sshfs", "/home/u/"));
        assert!(snap_shares_mount("/home/u/pCloudDrive", "fuse", "/home/u"));
        assert!(!snap_shares_mount("/home/u/disk", "fuseblk", "/home/u"));
        assert!(!snap_shares_mount(
            "/home/user2/box",
            "fuse.sshfs",
            "/home/u"
        ));
        assert!(!snap_shares_mount("/home/u2/box", "fuse.rclone", "/home/u"));
        assert!(!snap_shares_mount("/home/u/box", "fuse.rclone", ""));
        assert!(snap_shares_mount("/run/media/u/DISK", "ext4", "/home/u"));
        assert!(!snap_shares_mount(
            "/var/lib/snapd/hostfs/mnt/x",
            "nfs4",
            "/home/u"
        ));
    }

    #[test]
    fn a_host_table_is_listed_as_before() {
        let host = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
/dev/loop3 /snap/core22/2045 squashfs ro 0 0
tmpfs /run tmpfs rw 0 0
/dev/sdb1 /media/u/STICK vfat rw 0 0
/dev/sdb1 /media/u/STICK vfat rw 0 0
";
        assert_eq!(
            points(&listed_mounts(host, None)),
            ["/", "/media/u/STICK", "/media/u/STICK"]
        );
    }

    #[test]
    fn the_efi_system_partition_goes_by_type_not_by_size() {
        const MB: u64 = 1 << 20;
        for efi in [
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
            "0xef",
        ] {
            assert!(
                listable_partition("sda1", "vfat", 512 * MB, "", efi).is_none(),
                "{efi}"
            );
        }
        // A 256 MB FAT stick and a GPT basic-data FAT partition are listed.
        for stick in ["0x0c", "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7", ""] {
            let row = listable_partition("sdc1", "vfat", 256 * MB, "STICK", stick);
            assert_eq!(row.map(|r| r.name), Some("STICK".to_string()), "{stick}");
        }
    }
}
