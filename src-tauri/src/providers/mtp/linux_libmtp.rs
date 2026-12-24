//! Linux libmtp backend for MTP portable devices (APPENDIX-MTP Phase 2).
//!
//! Compiled only when `build.rs` finds libmtp via pkg-config and sets
//! `cfg(mtp_libmtp)`. Hosts without `libmtp-dev` keep the Null backend and
//! CI stays green.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

#![cfg(all(target_os = "linux", mtp_libmtp))]

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;
use std::ptr;
use std::sync::{Arc, Mutex, Once};

use async_trait::async_trait;

use crate::providers::mtp::backend::{
    MtpBackend, MtpDestination, MtpDeviceInfo, MtpObject, MtpObjectId, MtpProgress, MtpStorage,
};
use crate::providers::types::ProviderError;

// ─── Minimal FFI surface (libmtp 1.1.x) ─────────────────────────────────────

const LIBMTP_FILES_AND_FOLDERS_ROOT: u32 = 0xffff_ffff;
const LIBMTP_STORAGE_SORTBY_NOTSORTED: c_int = 0;
const LIBMTP_FILETYPE_FOLDER: c_int = 0;
const LIBMTP_FILETYPE_UNKNOWN: c_int = 44; // last enum member in 1.1.21

const LIBMTP_ERROR_NONE: c_int = 0;
const LIBMTP_ERROR_NO_DEVICE_ATTACHED: c_int = 5;
const LIBMTP_ERROR_CONNECTING: c_int = 7;
const LIBMTP_ERROR_STORAGE_FULL: c_int = 6;
#[allow(dead_code)]
const LIBMTP_ERROR_CANCELLED: c_int = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct LibmtpDeviceEntry {
    vendor: *mut c_char,
    vendor_id: u16,
    product: *mut c_char,
    product_id: u16,
    device_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LibmtpRawDevice {
    device_entry: LibmtpDeviceEntry,
    bus_location: u32,
    devnum: u8,
}

#[repr(C)]
struct LibmtpDeviceStorage {
    id: u32,
    storage_type: u16,
    filesystem_type: u16,
    access_capability: u16,
    max_capacity: u64,
    free_space_in_bytes: u64,
    free_space_in_objects: u64,
    storage_description: *mut c_char,
    volume_identifier: *mut c_char,
    next: *mut LibmtpDeviceStorage,
    prev: *mut LibmtpDeviceStorage,
}

/// Opaque device handle: we only read the `storage` field (offset after known
/// prefix). Layout matches libmtp 1.1.x `LIBMTP_mtpdevice_struct`.
#[repr(C)]
struct LibmtpMtpDevice {
    object_bitsize: u8,
    params: *mut c_void,
    usbinfo: *mut c_void,
    storage: *mut LibmtpDeviceStorage,
    // remainder unused by us
}

#[repr(C)]
struct LibmtpFile {
    item_id: u32,
    parent_id: u32,
    storage_id: u32,
    filename: *mut c_char,
    filesize: u64,
    modificationdate: libc::time_t,
    filetype: c_int,
    next: *mut LibmtpFile,
}

type LibmtpProgressFunc =
    Option<unsafe extern "C" fn(sent: u64, total: u64, data: *const c_void) -> c_int>;

#[link(name = "mtp")]
extern "C" {
    fn LIBMTP_Init();
    fn LIBMTP_Detect_Raw_Devices(devices: *mut *mut LibmtpRawDevice, numdevs: *mut c_int) -> c_int;
    fn LIBMTP_Open_Raw_Device(raw: *mut LibmtpRawDevice) -> *mut LibmtpMtpDevice;
    fn LIBMTP_Open_Raw_Device_Uncached(raw: *mut LibmtpRawDevice) -> *mut LibmtpMtpDevice;
    fn LIBMTP_Release_Device(device: *mut LibmtpMtpDevice);
    fn LIBMTP_Get_Storage(device: *mut LibmtpMtpDevice, sortby: c_int) -> c_int;
    fn LIBMTP_Get_Friendlyname(device: *mut LibmtpMtpDevice) -> *mut c_char;
    fn LIBMTP_Get_Modelname(device: *mut LibmtpMtpDevice) -> *mut c_char;
    fn LIBMTP_Get_Serialnumber(device: *mut LibmtpMtpDevice) -> *mut c_char;
    fn LIBMTP_Get_Manufacturername(device: *mut LibmtpMtpDevice) -> *mut c_char;
    fn LIBMTP_Get_Files_And_Folders(
        device: *mut LibmtpMtpDevice,
        storage: u32,
        parent: u32,
    ) -> *mut LibmtpFile;
    fn LIBMTP_Get_File_To_File(
        device: *mut LibmtpMtpDevice,
        id: u32,
        path: *const c_char,
        callback: LibmtpProgressFunc,
        data: *const c_void,
    ) -> c_int;
    fn LIBMTP_Send_File_From_File(
        device: *mut LibmtpMtpDevice,
        path: *const c_char,
        filedata: *mut LibmtpFile,
        callback: LibmtpProgressFunc,
        data: *const c_void,
    ) -> c_int;
    fn LIBMTP_Delete_Object(device: *mut LibmtpMtpDevice, object_id: u32) -> c_int;
    fn LIBMTP_Create_Folder(
        device: *mut LibmtpMtpDevice,
        name: *mut c_char,
        parent_id: u32,
        storage_id: u32,
    ) -> u32;
    fn LIBMTP_new_file_t() -> *mut LibmtpFile;
    fn LIBMTP_destroy_file_t(file: *mut LibmtpFile);
    fn LIBMTP_Clear_Errorstack(device: *mut LibmtpMtpDevice);
    fn LIBMTP_Get_Errorstack(device: *mut LibmtpMtpDevice) -> *mut LibmtpError;
}

#[repr(C)]
struct LibmtpError {
    errornumber: c_int,
    error_text: *mut c_char,
    next: *mut LibmtpError,
}

// ─── Process-wide serialization (libmtp is not thread-safe) ─────────────────

static INIT: Once = Once::new();
/// Global lock: every libmtp call in this process must hold it.
static LIBMTP_LOCK: Mutex<()> = Mutex::new(());

fn ensure_init() {
    // SAFETY: LIBMTP_Init takes no arguments and has no pointer preconditions; Once::call_once runs it exactly once before other libmtp calls made via ensure_init.
    INIT.call_once(|| unsafe {
        LIBMTP_Init();
    });
}

fn cstr_opt(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: p is checked non-null above and callers pass only libmtp-owned NUL-terminated C strings, which stay alive for the copy made from the returned &CStr below.
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .ok()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// Frees a string a `LIBMTP_Get_*` function returned. libmtp allocates it
/// with malloc and documents that the caller frees it. `LIBMTP_FreeMemory`
/// is only a wrapper around `free`, and it exists only from libmtp 1.1.21:
/// calling it fails to link against 1.1.19 (Ubuntu 22.04) and 1.1.20
/// (Debian 12).
fn free_c_string(p: *mut c_char) {
    if !p.is_null() {
        // SAFETY: p is checked non-null and, by this helper's callers, is a string a LIBMTP_Get_* function allocated with malloc and handed over to be freed once; on Linux libmtp and this process share the system C allocator, so free is the matching deallocator.
        unsafe { libc::free(p as *mut c_void) };
    }
}

fn raw_device_id(raw: &LibmtpRawDevice) -> String {
    format!("usb:{}:{}", raw.bus_location, raw.devnum)
}

fn parse_device_id(id: &str) -> Result<(u32, u8), ProviderError> {
    // Format: usb:{bus}:{devnum}
    let rest = id.strip_prefix("usb:").ok_or_else(|| {
        ProviderError::InvalidConfig(format!(
            "invalid MTP device_id (expected usb:bus:dev): {id}"
        ))
    })?;
    let mut parts = rest.split(':');
    let bus: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ProviderError::InvalidConfig(format!("invalid MTP bus in {id}")))?;
    let dev: u8 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ProviderError::InvalidConfig(format!("invalid MTP devnum in {id}")))?;
    if parts.next().is_some() {
        return Err(ProviderError::InvalidConfig(format!(
            "invalid MTP device_id (extra segments): {id}"
        )));
    }
    Ok((bus, dev))
}

fn map_detect_error(code: c_int) -> ProviderError {
    match code {
        LIBMTP_ERROR_NONE => ProviderError::NetworkError("libmtp detect returned NONE".into()),
        LIBMTP_ERROR_NO_DEVICE_ATTACHED => {
            // Treat as empty list at call site; this is for unexpected paths.
            ProviderError::NotFound("no MTP device attached".into())
        }
        LIBMTP_ERROR_CONNECTING => ProviderError::ConnectionFailed(
            "could not connect to MTP device (busy or permission denied; unmount gvfs/nautilus MTP if open)".into(),
        ),
        other => ProviderError::ConnectionFailed(format!("libmtp detect error code {other}")),
    }
}

fn device_error_message(device: *mut LibmtpMtpDevice) -> String {
    if device.is_null() {
        return "null device".into();
    }
    // SAFETY: device was checked non-null just above and callers pass an open device under LIBMTP_LOCK; error list nodes are followed only while non-null, then cleared.
    unsafe {
        let mut cur = LIBMTP_Get_Errorstack(device);
        let mut parts = Vec::new();
        while !cur.is_null() {
            if let Some(t) = cstr_opt((*cur).error_text) {
                parts.push(t);
            }
            cur = (*cur).next;
        }
        LIBMTP_Clear_Errorstack(device);
        if parts.is_empty() {
            "libmtp operation failed".into()
        } else {
            parts.join("; ")
        }
    }
}

fn friendly_busy(msg: &str) -> ProviderError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("busy")
        || lower.contains("claim")
        || lower.contains("access")
        || lower.contains("resource")
    {
        ProviderError::ConnectionFailed(
            "MTP device is busy (another program such as a file manager may have it open). Close that session and retry.".into(),
        )
    } else {
        ProviderError::ConnectionFailed(msg.to_string())
    }
}

fn is_busy_connection_error(err: &ProviderError) -> bool {
    match err {
        ProviderError::ConnectionFailed(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("busy")
                || lower.contains("file manager")
                || lower.contains("gvfs")
                || lower.contains("nautilus")
                || lower.contains("claim")
        }
        _ => false,
    }
}

/// gvfs FUSE dir names look like `mtp:host=%5Busb%3A002%2C015%5D` or
/// `mtp:host=Sony_XQ-DQ54_QV770LUNJD`.
fn is_gvfs_mtp_mount_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("mtp:") || lower.starts_with("gphoto2:")
}

/// Soft-release + pause gvfs so libmtp can open without a mid-open reclaim race.
///
/// Live evidence (Sony Xperia / gvfs): killing `gvfsd-mtp` alone is not enough.
/// `gvfs-mtp-volume-monitor` dbus-activates a new worker within hundreds of ms
/// and re-claims the USB node during settle / Detect / Open. Fix:
/// 1. Unmount gvfs MTP mounts
/// 2. SIGTERM **workers** (`gvfsd-mtp`, `gvfsd-gphoto2`) so they drop the USB claim
/// 3. SIGSTOP **volume monitors** so they cannot respawn workers mid-open
/// 4. SIGTERM other USB node holders (never self)
/// 5. Poll until free (re-kill workers if they return)
/// 6. Short settle, then open immediately
///
/// Returns monitor PIDs that were stopped; caller **must** `resume_gvfs_mtp_monitors`
/// after the open attempt (success or fail) so Nautilus can quiet re-automount
/// once AeroFTP disconnects.
///
/// Best-effort: missing `gio` or permission errors are ignored.
fn release_gvfs_mtp_claim(device_id: Option<&str>) -> Vec<i32> {
    // Ask gvfs to let go the clean way, then *give it time to finish*. A
    // SIGTERM here truncates the very close we just requested and leaves the
    // phone's PTP session dangling. Measured on the Sony Xperia: given the
    // chance, gvfsd-mtp exits on its own 1.14s after the unmount. Monitors must
    // still be running for this: gvfsd-mtp talks to them while shutting down,
    // so freezing them first can stall the graceful exit we are waiting for.
    unmount_gvfs_mtp_mounts();
    wait_for_gvfs_workers_to_exit(std::time::Duration::from_millis(2000));

    // Only now insist: whatever survived the graceful path gets SIGTERM.
    signal_processes_matching(GVFS_MTP_WORKER_NAMES, libc::SIGTERM);
    // Freeze monitors so they cannot restart workers during open.
    let mut stopped = stop_gvfs_mtp_monitors();
    if let Some(id) = device_id {
        if let Ok((bus, devnum)) = parse_device_id(id) {
            force_release_usb_node(bus, devnum);
        }
    }

    let parsed = device_id.and_then(|id| parse_device_id(id).ok());
    for _ in 0..8 {
        // Re-stop monitors that dbus-activated after our first pass.
        let more = stop_gvfs_mtp_monitors();
        for pid in more {
            if !stopped.contains(&pid) {
                stopped.push(pid);
            }
        }
        signal_processes_matching(GVFS_MTP_WORKER_NAMES, libc::SIGTERM);
        if let Some((bus, dev)) = parsed {
            force_release_usb_node(bus, dev);
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
        let workers = processes_matching_present(GVFS_MTP_WORKER_NAMES);
        let foreign = parsed
            .map(|(bus, dev)| usb_node_has_foreign_holders(bus, dev))
            .unwrap_or(false);
        if !workers && !foreign {
            break;
        }
        tracing::info!(
            target: "mtp",
            workers_present = workers,
            foreign_holders = foreign,
            "MTP soft-release: workers/holders still present; retrying"
        );
    }

    // Monitors are SIGSTOP'd, so a longer settle is safe from gvfs reclaim.
    // Android often needs a few hundred ms after gvfsd-mtp dies to close its
    // PTP session; opening too soon yields PTP_ERROR_IO + libmtp USB reset.
    std::thread::sleep(std::time::Duration::from_millis(600));
    stopped
}

/// Wait for gvfs MTP workers to exit by themselves after a clean unmount.
///
/// Returns true if none are left. Polls instead of sleeping a fixed amount so a
/// fast desktop is not punished and a slow one is not cut off mid-close.
fn wait_for_gvfs_workers_to_exit(timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !processes_matching_present(GVFS_MTP_WORKER_NAMES) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            tracing::info!(
                target: "mtp",
                "MTP soft-release: gvfs worker still alive after clean unmount; escalating to SIGTERM"
            );
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn unmount_gvfs_mtp_mounts() {
    // Never run unbounded `gio`: if a volume monitor is SIGSTOP'd (or dbus is
    // wedged), `gio mount -s` blocks ~60s on IsSupported() and the phone can
    // sleep/unplug mid-open. Cap each call at 1.5s.
    for scheme in ["mtp", "gphoto2"] {
        run_gio_timed(&["mount", "-s", scheme]);
    }

    // SAFETY: libc::getuid takes no arguments, has no pointer preconditions, and cannot fail.
    let uid = unsafe { libc::getuid() };
    let gvfs_dir = format!("/run/user/{uid}/gvfs");
    if let Ok(entries) = std::fs::read_dir(&gvfs_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !is_gvfs_mtp_mount_name(&name) {
                continue;
            }
            let path = entry.path();
            let path_s = path.to_string_lossy();
            run_gio_timed(&["mount", "-u", path_s.as_ref()]);
        }
    }
}

/// Best-effort `gio` with a hard wall-clock limit (kills the child on expiry).
fn run_gio_timed(args: &[&str]) {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = match Command::new("gio")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return,
    };
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                return;
            }
        }
    }
}

/// Workers that hold libusb on the phone. Kill (SIGTERM) to drop the claim.
const GVFS_MTP_WORKER_NAMES: &[&str] = &["gvfsd-mtp", "gvfsd-gphoto2"];
/// Volume monitors that respawn workers. Freeze (SIGSTOP) across open.
const GVFS_MTP_MONITOR_NAMES: &[&str] = &["gvfs-mtp-volume-monitor", "gvfs-gphoto2-volume-monitor"];
/// All names used by unit tests for basename matching.
#[cfg(test)]
const GVFS_MTP_PROCESS_NAMES: &[&str] = &[
    "gvfsd-mtp",
    "gvfsd-gphoto2",
    "gvfs-mtp-volume-monitor",
    "gvfs-gphoto2-volume-monitor",
];

fn processes_matching_present(names: &[&str]) -> bool {
    let Ok(proc) = std::fs::read_dir("/proc") else {
        return false;
    };
    let self_pid = std::process::id() as i32;
    for entry in proc.flatten() {
        let pid: i32 = match entry.file_name().to_string_lossy().parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        if process_exe_basename_matches(pid, names) {
            return true;
        }
    }
    false
}

fn signal_processes_matching(names: &[&str], sig: i32) {
    let Ok(proc) = std::fs::read_dir("/proc") else {
        return;
    };
    let self_pid = std::process::id() as i32;
    for entry in proc.flatten() {
        let pid: i32 = match entry.file_name().to_string_lossy().parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        if !process_exe_basename_matches(pid, names) {
            continue;
        }
        // SAFETY: pid was parsed from /proc, checked greater than 1 and not self, and its exe matched the caller-supplied names above; kill takes no pointers.
        unsafe {
            libc::kill(pid, sig);
        }
        tracing::info!(
            target: "mtp",
            pid,
            sig,
            "released system MTP claim: signal gvfs process"
        );
    }
}

/// SIGSTOP gvfs MTP/gphoto2 volume monitors; returns their PIDs for later CONT.
fn stop_gvfs_mtp_monitors() -> Vec<i32> {
    let Ok(proc) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let self_pid = std::process::id() as i32;
    let mut out = Vec::new();
    for entry in proc.flatten() {
        let pid: i32 = match entry.file_name().to_string_lossy().parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        if !process_exe_basename_matches(pid, GVFS_MTP_MONITOR_NAMES) {
            continue;
        }
        // SAFETY: pid was parsed from /proc, checked greater than 1 and not self, and its exe basename matched the gvfs monitor names above; kill takes no pointers.
        unsafe {
            libc::kill(pid, libc::SIGSTOP);
        }
        tracing::info!(
            target: "mtp",
            pid,
            "paused gvfs MTP volume monitor (SIGSTOP) for open"
        );
        out.push(pid);
    }
    out
}

/// Resume monitors stopped for open (best-effort SIGCONT).
fn resume_gvfs_mtp_monitors(pids: &[i32]) {
    for &pid in pids {
        if pid <= 1 {
            continue;
        }
        // Skip if process already exited.
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        // SAFETY: pid was checked greater than 1 and its /proc entry exists above, and sig is the fixed SIGCONT constant; kill takes no pointers and an exited pid just returns ESRCH.
        unsafe {
            libc::kill(pid, libc::SIGCONT);
        }
        tracing::info!(
            target: "mtp",
            pid,
            "resumed gvfs MTP volume monitor (SIGCONT)"
        );
    }
}

/// Match `/proc/<pid>/exe` basename (or first argv token) against `names`.
fn process_exe_basename_matches(pid: i32, names: &[&str]) -> bool {
    let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
    // Prefer exe symlink: stable even when argv0 is a short name.
    if let Ok(link) = std::fs::read_link(proc_dir.join("exe")) {
        if let Some(base) = link.file_name().and_then(|s| s.to_str()) {
            if names.contains(&base) {
                return true;
            }
        }
    }
    let Ok(raw) = std::fs::read(proc_dir.join("cmdline")) else {
        return false;
    };
    let first = raw.split(|b| *b == 0).find(|s| !s.is_empty());
    let Some(first) = first else {
        return false;
    };
    let arg0 = String::from_utf8_lossy(first);
    let arg0_str: &str = arg0.as_ref();
    let base = std::path::Path::new(arg0_str)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(arg0_str);
    names.contains(&base)
}

/// Request one SIGTERM through `send` per USB node holder `fuser` printed on
/// stdout (space-separated pids). A token is skipped when it is not a pid, is
/// ours (after a failed open libmtp may still hold a partial claim on the
/// node), or does not name one single process.
fn request_fuser_holder_sigterms(stdout: &str, self_pid: u32, mut send: impl FnMut(libc::pid_t)) {
    for tok in stdout.split_whitespace() {
        let Ok(pid) = tok.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        if let Some(raw_pid) = crate::util::pid::single_process_pid(pid) {
            send(raw_pid);
        }
    }
}

/// Best-effort: SIGTERM other processes still holding the USB device node.
///
/// Never kill our own PID: after a failed open, libmtp may still hold a partial
/// claim on the node; `fuser -k` would terminate the AeroFTP/test process.
fn force_release_usb_node(bus: u32, devnum: u8) {
    let node = format!("/dev/bus/usb/{bus:03}/{devnum:03}");
    if !std::path::Path::new(&node).exists() {
        return;
    }
    let Ok(output) = std::process::Command::new("fuser").arg(&node).output() else {
        return;
    };
    // fuser prints space-separated PIDs on stdout (and may write noise on stderr).
    let stdout = String::from_utf8_lossy(&output.stdout);
    request_fuser_holder_sigterms(&stdout, std::process::id(), |raw_pid| {
        // SAFETY: request_fuser_holder_sigterms passes only a non-self pid in 1..=pid_t::MAX parsed from fuser output and sig is the fixed SIGTERM constant; kill takes no pointers and a dead pid just returns ESRCH.
        unsafe {
            libc::kill(raw_pid, libc::SIGTERM);
        }
        tracing::info!(
            target: "mtp",
            pid = raw_pid,
            %node,
            "released system MTP claim: SIGTERM USB node holder"
        );
    });
}

/// True if any process other than self holds `/dev/bus/usb/BBB/DDD`.
fn usb_node_has_foreign_holders(bus: u32, devnum: u8) -> bool {
    let node = format!("/dev/bus/usb/{bus:03}/{devnum:03}");
    if !std::path::Path::new(&node).exists() {
        return false;
    }
    let Ok(output) = std::process::Command::new("fuser").arg(&node).output() else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let self_pid = std::process::id();
    stdout.split_whitespace().any(|tok| {
        tok.parse::<u32>()
            .map(|pid| pid != 0 && pid != self_pid)
            .unwrap_or(false)
    })
}

/// Best-effort `USBDEVFS_RESET` after a failed libmtp open so we do not leave
/// our own process holding the usbfs node (live: fuser shows aeroftp after
/// PTP_ERROR_IO + libmtp USB reset).
///
/// Linux `USBDEVFS_RESET` is `_IO('U', 20)` → `0x5514` on common archs.
fn usbdevfs_reset_node(bus: u32, devnum: u8) {
    let node = format!("/dev/bus/usb/{bus:03}/{devnum:03}");
    let c_path = match std::ffi::CString::new(node.as_str()) {
        Ok(p) => p,
        Err(_) => return,
    };
    // SAFETY: path is a NUL-terminated C string we own for the open call.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR) };
    if fd < 0 {
        tracing::debug!(target: "mtp", %node, "usbdevfs reset: open failed");
        return;
    }
    const USBDEVFS_RESET: libc::c_ulong = 0x5514;
    // SAFETY: fd is a valid usbfs descriptor; RESET takes no arg pointer.
    let rc = unsafe { libc::ioctl(fd, USBDEVFS_RESET) };
    // SAFETY: fd is the descriptor opened above, still open, and closed exactly once here.
    unsafe {
        libc::close(fd);
    }
    if rc == 0 {
        tracing::info!(target: "mtp", %node, "usbdevfs reset after failed MTP open");
        // Brief settle so re-detect sees a stable node.
        std::thread::sleep(std::time::Duration::from_millis(300));
    } else {
        tracing::debug!(target: "mtp", %node, "usbdevfs reset failed rc={rc}");
    }
}

fn parse_handle(handle: &str) -> Result<u32, ProviderError> {
    if let Some(rest) = handle.strip_prefix("storage:") {
        return rest
            .parse::<u32>()
            .map_err(|_| ProviderError::InvalidPath(format!("bad storage handle: {handle}")));
    }
    handle
        .parse::<u32>()
        .map_err(|_| ProviderError::InvalidPath(format!("bad object handle: {handle}")))
}

fn parse_storage_id(s: &str) -> Result<u32, ProviderError> {
    s.parse::<u32>()
        .map_err(|_| ProviderError::InvalidPath(format!("bad storage_id: {s}")))
}

unsafe extern "C" fn progress_trampoline(sent: u64, total: u64, data: *const c_void) -> c_int {
    if data.is_null() {
        return 0;
    }
    // data points to Box<dyn Fn(u64, u64) + Send> kept alive by the caller.
    let cb = &*(data as *const Box<dyn Fn(u64, u64) + Send>);
    cb(sent, total);
    0
}

// ─── Backend state ──────────────────────────────────────────────────────────

struct Inner {
    device: *mut LibmtpMtpDevice,
    device_id: Option<String>,
    display_name: Option<String>,
}

// SAFETY: `device` is only touched while holding LIBMTP_LOCK + Inner mutex.
unsafe impl Send for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        if !self.device.is_null() {
            let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            ensure_init();
            // SAFETY: self.device is non-null in this branch, is our owned open handle, and is released under LIBMTP_LOCK then reset to null, so it is not released twice.
            unsafe {
                LIBMTP_Release_Device(self.device);
            }
            self.device = ptr::null_mut();
        }
    }
}

/// libmtp-backed [`MtpBackend`] for Linux.
pub struct LinuxLibmtpBackend {
    inner: Arc<Mutex<Inner>>,
}

impl LinuxLibmtpBackend {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                device: ptr::null_mut(),
                device_id: None,
                display_name: None,
            })),
        }
    }

    fn lock_inner(&self) -> Result<std::sync::MutexGuard<'_, Inner>, ProviderError> {
        self.inner
            .lock()
            .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))
    }
}

impl Default for LinuxLibmtpBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Read USB iSerial from sysfs for `bus:devnum` without claiming the interface.
///
/// Prefer this over a brief libmtp open during list/detect so PLACES polling
/// does not fight gvfs or an already-open AeroFTP session.
///
/// Note: `/sys/bus/usb/devices` mixes device nodes (`5-1`) with interfaces
/// (`5-1:1.0`) and hubs. Skip entries missing busnum/devnum; do not `?` out of
/// the whole scan on the first incomplete row.
fn usb_sysfs_serial(bus: u32, devnum: u8) -> Option<String> {
    let dir = std::fs::read_dir("/sys/bus/usb/devices").ok()?;
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(busnum) = std::fs::read_to_string(path.join("busnum"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        else {
            continue;
        };
        let Some(dn) = std::fs::read_to_string(path.join("devnum"))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok())
        else {
            continue;
        };
        if busnum != bus || dn != devnum {
            continue;
        }
        let serial = std::fs::read_to_string(path.join("serial")).ok()?;
        let s = serial.trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
        return None;
    }
    None
}

/// Prefer USB iProduct (+ manufacturer) from sysfs over libmtp's stale device DB.
///
/// libmtp's built-in VID/PID table is often wrong for newer phones (e.g. Sony
/// Xperia 1 V `0FCE:020D` is labelled "Xperia 5 II Phone"). Kernel sysfs
/// exposes the real USB string descriptors: `product` = iProduct (e.g.
/// "XQ-DQ54"), `manufacturer` = iManufacturer (e.g. "Sony").
///
/// Match `idVendor`/`idProduct` as 4-digit lowercase hex. When `serial` is
/// given, prefer the node whose `serial` matches; otherwise return the first
/// VID/PID hit. Returns `None` when sysfs has no matching device node (other
/// platforms, missing perms, empty descriptors) so callers fall back to
/// friendly/model strings.
///
/// Pure over `sysfs_root` so unit tests can pass a fixture directory.
fn usb_iproduct_for(vid: u16, pid: u16, serial: Option<&str>, sysfs_root: &Path) -> Option<String> {
    let want_vid = format!("{vid:04x}");
    let want_pid = format!("{pid:04x}");
    let want_serial = serial.map(str::trim).filter(|s| !s.is_empty());

    let dir = std::fs::read_dir(sysfs_root).ok()?;
    let mut fallback: Option<String> = None;

    for entry in dir.flatten() {
        let path = entry.path();
        // Device nodes carry idVendor/idProduct; interface nodes (5-1:1.0) skip.
        let Some(iv) = std::fs::read_to_string(path.join("idVendor"))
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(ip) = std::fs::read_to_string(path.join("idProduct"))
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if iv != want_vid || ip != want_pid {
            continue;
        }

        let product = std::fs::read_to_string(path.join("product"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let manufacturer = std::fs::read_to_string(path.join("manufacturer"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let display = match (manufacturer.as_deref(), product.as_deref()) {
            (Some(m), Some(p)) => format!("{m} {p}"),
            (None, Some(p)) => p.to_string(),
            (Some(m), None) => m.to_string(),
            _ => continue,
        };

        if let Some(want) = want_serial {
            let sys_serial = std::fs::read_to_string(path.join("serial"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if sys_serial.as_deref() == Some(want) {
                return Some(display);
            }
            // VID/PID hit without serial match: keep as weak fallback.
            if fallback.is_none() {
                fallback = Some(display);
            }
        } else {
            return Some(display);
        }
    }
    fallback
}

/// Live-path helper: look up iProduct under the real sysfs USB tree.
fn usb_iproduct_live(vid: u16, pid: u16, serial: Option<&str>) -> Option<String> {
    usb_iproduct_for(vid, pid, serial, Path::new("/sys/bus/usb/devices"))
}

/// Brief open → `LIBMTP_Get_Serialnumber` → release, using a pointer into the
/// live `Detect_Raw_Devices` array (same open rule as `open_raw_by_id_locked`).
///
/// Caller must hold `LIBMTP_LOCK`. Always releases on success path; never leaves
/// a dual-open USB session for list/detect.
unsafe fn serial_via_brief_open(raw_ref: *mut LibmtpRawDevice) -> Option<String> {
    if raw_ref.is_null() {
        return None;
    }
    let mut dev = LIBMTP_Open_Raw_Device_Uncached(raw_ref);
    if dev.is_null() {
        dev = LIBMTP_Open_Raw_Device(raw_ref);
    }
    if dev.is_null() {
        return None;
    }
    let serial_ptr = LIBMTP_Get_Serialnumber(dev);
    let owned = cstr_opt(serial_ptr);
    free_c_string(serial_ptr);
    LIBMTP_Release_Device(dev);
    owned
}

/// Caller must hold `LIBMTP_LOCK`.
///
/// Returns owned device rows. The raw libmtp array is freed before return;
/// only POD fields of `LibmtpRawDevice` are copied (safe for list/display).
///
/// Identity for device profiles (APPENDIX-DEVICE-PROFILES Phase 0):
/// - `vendor_id` / `product_id` always from the raw entry
/// - `serial` from sysfs iSerial when present; else brief open+Get_Serialnumber
/// - never leaves the device open after list
fn detect_raw_devices_locked(
) -> Result<Vec<(String, MtpDeviceInfo, LibmtpRawDevice)>, ProviderError> {
    ensure_init();

    let mut raw_ptr: *mut LibmtpRawDevice = ptr::null_mut();
    let mut num: c_int = 0;
    // SAFETY: raw_ptr and num are live stack locals whose addresses are the two out-parameters; libmtp writes them before the rc, num and null checks below.
    let rc = unsafe { LIBMTP_Detect_Raw_Devices(&mut raw_ptr, &mut num) };
    if rc == LIBMTP_ERROR_NO_DEVICE_ATTACHED || (rc == LIBMTP_ERROR_NONE && num == 0) {
        return Ok(Vec::new());
    }
    if rc != LIBMTP_ERROR_NONE {
        return Err(map_detect_error(rc));
    }
    if raw_ptr.is_null() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(num as usize);
    // SAFETY: rc is NONE and raw_ptr non-null was checked above, so add(i) for i in 0..num is in bounds; the array is freed once with libc::free after copying all entries.
    unsafe {
        for i in 0..num as usize {
            let raw = *raw_ptr.add(i);
            let id = raw_device_id(&raw);
            // Prefer sysfs (no exclusive claim). Fall back to brief open only
            // when iSerial is missing; open failure leaves serial None but
            // vid/pid still support a weak fingerprint.
            let serial = usb_sysfs_serial(raw.bus_location, raw.devnum)
                .or_else(|| serial_via_brief_open(raw_ptr.add(i)));
            // Prefer USB iProduct/iManufacturer from sysfs (truthful model code)
            // over libmtp's stale device_entry product string.
            let display = usb_iproduct_live(
                raw.device_entry.vendor_id,
                raw.device_entry.product_id,
                serial.as_deref(),
            )
            .unwrap_or_else(|| {
                let product = cstr_opt(raw.device_entry.product);
                let vendor = cstr_opt(raw.device_entry.vendor);
                match (vendor.as_deref(), product.as_deref()) {
                    (Some(v), Some(p)) => format!("{v} {p}"),
                    (None, Some(p)) => p.to_string(),
                    (Some(v), None) => v.to_string(),
                    _ => format!(
                        "MTP {:04x}:{:04x}",
                        raw.device_entry.vendor_id, raw.device_entry.product_id
                    ),
                }
            });
            let info = MtpDeviceInfo {
                device_id: id.clone(),
                display_name: display,
                serial,
                vendor_id: Some(raw.device_entry.vendor_id),
                product_id: Some(raw.device_entry.product_id),
                bus_location: Some(format!("{}:{}", raw.bus_location, raw.devnum)),
                platform: "linux-libmtp".into(),
                storages_hint: 0,
            };
            out.push((id, info, raw));
        }
        libc::free(raw_ptr as *mut c_void);
    }
    Ok(out)
}

fn detect_raw_devices() -> Result<Vec<(String, MtpDeviceInfo, LibmtpRawDevice)>, ProviderError> {
    let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    detect_raw_devices_locked()
}

/// Caller must hold `LIBMTP_LOCK`.
///
/// Open must use a pointer into the live `Detect_Raw_Devices` allocation (same
/// pattern as libmtp examples and our C smoke). Freeing the array before
/// `LIBMTP_Open_Raw_Device*` can leave dangling internal pointers and yields
/// PTP_ERROR_IO on some Sony/Android devices even when detect succeeds.
fn open_raw_by_id_locked(device_id: &str) -> Result<(*mut LibmtpMtpDevice, String), ProviderError> {
    let (bus, devnum) = parse_device_id(device_id)?;
    ensure_init();

    let mut raw_ptr: *mut LibmtpRawDevice = ptr::null_mut();
    let mut num: c_int = 0;
    // SAFETY: raw_ptr and num are live stack locals whose addresses are the two out-parameters; libmtp writes them before the rc, num and null checks below.
    let rc = unsafe { LIBMTP_Detect_Raw_Devices(&mut raw_ptr, &mut num) };
    if rc == LIBMTP_ERROR_NO_DEVICE_ATTACHED || (rc == LIBMTP_ERROR_NONE && num == 0) {
        return Err(ProviderError::NotFound(format!(
            "MTP device {device_id} not found (unplugged or not in file-transfer mode)"
        )));
    }
    if rc != LIBMTP_ERROR_NONE {
        return Err(map_detect_error(rc));
    }
    if raw_ptr.is_null() || num < 1 {
        return Err(ProviderError::NotFound(format!(
            "MTP device {device_id} not found (unplugged or not in file-transfer mode)"
        )));
    }

    let mut match_idx: Option<usize> = None;
    // SAFETY: raw_ptr was checked non-null with num at least 1 above, so add(i) for i in 0..num stays inside the Detect_Raw_Devices allocation; only borrowed reads are made.
    unsafe {
        for i in 0..num as usize {
            let raw = &*raw_ptr.add(i);
            let id = raw_device_id(raw);
            if id == device_id || (raw.bus_location == bus && raw.devnum == devnum) {
                match_idx = Some(i);
                break;
            }
        }
    }
    let idx = match_idx.ok_or_else(|| {
        // SAFETY: raw_ptr is the non-null Detect_Raw_Devices allocation checked above, freed exactly once on this not-found path.
        unsafe {
            libc::free(raw_ptr as *mut c_void);
        }
        ProviderError::NotFound(format!(
            "MTP device {device_id} not found (unplugged or not in file-transfer mode)"
        ))
    })?;

    // Capture identity fields before free: raw_ptr is released after Open_Raw.
    // SAFETY: idx was matched within 0..num of the live raw_ptr array checked non-null above, and only POD fields are copied out before the array is freed.
    let (entry_vid, entry_pid, entry_bus, entry_devnum) = unsafe {
        let raw = &*raw_ptr.add(idx);
        (
            raw.device_entry.vendor_id,
            raw.device_entry.product_id,
            raw.bus_location,
            raw.devnum,
        )
    };

    // SAFETY: raw_ptr is the live Detect_Raw_Devices array and idx is a matched index within the checked num entries; the array is freed only after Open_Raw consumed raw_ref.
    let device = unsafe {
        let raw_ref = raw_ptr.add(idx);
        // Uncached first, restoring the order of `6152086cf`: both live-green
        // opens on the Sony Xperia used it, and no live open has been green
        // since `5cd3e5caf` flipped it. The order alone was not proven to be
        // the deciding factor (what decides an open is being the first MTP
        // session after plug, see `release_gvfs_mtp_claim`), so this only puts
        // us back on the sole configuration ever observed working.
        let mut dev = LIBMTP_Open_Raw_Device_Uncached(raw_ref);
        if dev.is_null() {
            dev = LIBMTP_Open_Raw_Device(raw_ref);
        }
        // Free detect array only after open has consumed the raw entry.
        libc::free(raw_ptr as *mut c_void);
        dev
    };
    if device.is_null() {
        // Drop leftover usbfs claim after a failed Open_Raw (libmtp USB-reset
        // path). Without this, fuser keeps aeroftp on the node and every
        // subsequent Connect fails busy until process restart.
        usbdevfs_reset_node(bus, devnum);
        // Be honest about what actually happened. The phone grants one MTP
        // session per physical connection: if the desktop file manager took it
        // at plug time, no amount of releasing or retrying wins it back, and
        // the old "close any remaining MTP client and retry" text sent users
        // hunting for a culprit that is usually AeroFTP itself. Only a replug
        // re-arms the device (verified: USBDEVFS_RESET does not).
        return Err(ProviderError::ConnectionFailed(
            "could not open the device: it grants a single MTP session per connection and something already used it (often the desktop file manager, which mounts phones automatically). Unplug the cable, plug it back in, then connect from AeroFTP before opening the phone anywhere else.".into(),
        ));
    }

    // Prefer USB iProduct from sysfs (real model code, e.g. "Sony XQ-DQ54")
    // over libmtp Friendlyname/Modelname (stale DB: 0FCE:020D → "Xperia 5 II").
    let display = {
        // SAFETY: device is the freshly opened non-null handle (null-checked above) used under LIBMTP_LOCK; the returned serial string is copied by cstr_opt then freed.
        let serial = usb_sysfs_serial(entry_bus, entry_devnum).or_else(|| unsafe {
            let serial_ptr = LIBMTP_Get_Serialnumber(device);
            let s = cstr_opt(serial_ptr);
            free_c_string(serial_ptr);
            s
        });
        if let Some(sys) = usb_iproduct_live(entry_vid, entry_pid, serial.as_deref()) {
            sys
        } else {
            // SAFETY: device is the freshly opened non-null handle (null-checked above) used under LIBMTP_LOCK; returned strings are copied via cstr_opt before being freed below.
            unsafe {
                let friendly = LIBMTP_Get_Friendlyname(device);
                let model = LIBMTP_Get_Modelname(device);
                let mfg = LIBMTP_Get_Manufacturername(device);
                let name = cstr_opt(friendly)
                    .or_else(|| {
                        let m = cstr_opt(model);
                        let v = cstr_opt(mfg);
                        match (v, m) {
                            (Some(v), Some(m)) => Some(format!("{v} {m}")),
                            (None, Some(m)) => Some(m),
                            (Some(v), None) => Some(v),
                            _ => None,
                        }
                    })
                    .unwrap_or_else(|| device_id.to_string());
                free_c_string(friendly);
                free_c_string(model);
                free_c_string(mfg);
                name
            }
        }
    };

    Ok((device, display))
}

/// Caller must hold `LIBMTP_LOCK`.
fn list_storages_on_locked(device: *mut LibmtpMtpDevice) -> Result<Vec<MtpStorage>, ProviderError> {
    ensure_init();
    // SAFETY: device is the checked non-null open handle passed by callers under LIBMTP_LOCK, and sortby is the NOTSORTED constant defined above.
    let rc = unsafe { LIBMTP_Get_Storage(device, LIBMTP_STORAGE_SORTBY_NOTSORTED) };
    if rc != 0 {
        let msg = device_error_message(device);
        return Err(friendly_busy(&msg));
    }
    let mut out = Vec::new();
    // SAFETY: LIBMTP_Get_Storage succeeded just above (rc checked), so device.storage is the libmtp-owned list for this open device; nodes are followed only while non-null under LIBMTP_LOCK.
    unsafe {
        let mut cur = (*device).storage;
        while !cur.is_null() {
            let s = &*cur;
            let desc =
                cstr_opt(s.storage_description).unwrap_or_else(|| format!("Storage {}", s.id));
            out.push(MtpStorage {
                storage_id: s.id.to_string(),
                display_name: desc,
                total_bytes: if s.max_capacity > 0 {
                    Some(s.max_capacity)
                } else {
                    None
                },
                free_bytes: Some(s.free_space_in_bytes),
            });
            cur = s.next;
        }
    }
    Ok(out)
}

/// Caller must hold `LIBMTP_LOCK`.
fn list_objects_on_locked(
    device: *mut LibmtpMtpDevice,
    parent: Option<&MtpObjectId>,
    storage_id: Option<&str>,
) -> Result<Vec<MtpObject>, ProviderError> {
    let storage = match storage_id {
        Some(s) => parse_storage_id(s)?,
        None => {
            if let Some(p) = parent {
                parse_storage_id(&p.storage_id)?
            } else {
                return Err(ProviderError::InvalidPath(
                    "list_objects requires storage_id at storage root".into(),
                ));
            }
        }
    };
    let parent_handle = match parent {
        None => LIBMTP_FILES_AND_FOLDERS_ROOT,
        Some(p) if p.handle.starts_with("storage:") => LIBMTP_FILES_AND_FOLDERS_ROOT,
        Some(p) => parse_handle(&p.handle)?,
    };

    ensure_init();
    // SAFETY: device is the checked non-null open handle passed by callers under LIBMTP_LOCK, so clearing its error stack touches only libmtp-owned device state.
    unsafe { LIBMTP_Clear_Errorstack(device) };
    // SAFETY: device is the checked non-null open handle passed by callers under LIBMTP_LOCK, and storage/parent_handle are parsed u32 ids; the returned list is walked and destroyed below.
    let head = unsafe { LIBMTP_Get_Files_And_Folders(device, storage, parent_handle) };
    // SAFETY: device is the checked non-null open handle passed by callers under LIBMTP_LOCK, so reading its error stack is valid; only the result nullness is used here.
    let mut operation_error = if unsafe { LIBMTP_Get_Errorstack(device) }.is_null() {
        None
    } else {
        Some(ProviderError::ConnectionFailed(format!(
            "MTP folder enumeration failed: {}",
            device_error_message(device)
        )))
    };
    // NULL is empty only with a clear error stack. Also refuse partial
    // results accompanied by an error; they cannot prove absence.
    let mut out = Vec::new();
    // SAFETY: head is the list just returned by LIBMTP_Get_Files_And_Folders for this open device under LIBMTP_LOCK; nodes are followed only while non-null and each is destroyed before advancing.
    unsafe {
        let mut cur = head;
        while !cur.is_null() {
            let f = &*cur;
            let name = match super::backend::checked_object_name(cstr_opt(f.filename)) {
                Ok(name) => name,
                Err(error) => {
                    if operation_error.is_none() {
                        operation_error = Some(error);
                    }
                    String::new()
                }
            };
            let is_dir = f.filetype == LIBMTP_FILETYPE_FOLDER;
            let modified = if f.modificationdate > 0 {
                Some(f.modificationdate.to_string())
            } else {
                None
            };
            out.push(MtpObject {
                id: MtpObjectId {
                    storage_id: f.storage_id.to_string(),
                    handle: f.item_id.to_string(),
                },
                name,
                is_dir,
                size: if is_dir { 0 } else { f.filesize },
                modified,
            });
            let next = f.next;
            LIBMTP_destroy_file_t(cur);
            cur = next;
        }
    }
    super::backend::checked_object_listing(out, operation_error)
}

fn run_with_progress(
    on_progress: Option<MtpProgress>,
    mut op: impl FnMut(LibmtpProgressFunc, *const c_void) -> c_int,
) -> c_int {
    if let Some(cb) = on_progress {
        let data = &cb as *const Box<dyn Fn(u64, u64) + Send> as *const c_void;
        op(Some(progress_trampoline), data)
    } else {
        op(None, ptr::null())
    }
}

#[async_trait]
impl MtpBackend for LinuxLibmtpBackend {
    async fn list_devices(&self) -> Result<Vec<MtpDeviceInfo>, ProviderError> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _keep = inner; // keep Arc alive for lifetime consistency
            let found = detect_raw_devices()?;
            Ok(found.into_iter().map(|(_, info, _)| info).collect())
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP list_devices join: {e}")))?
    }

    async fn open(&mut self, device_id: &str) -> Result<(), ProviderError> {
        if device_id.trim().is_empty() {
            return Err(ProviderError::InvalidConfig(
                "MTP device_id is required".into(),
            ));
        }
        let id = device_id.to_string();
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if !guard.device.is_null() {
                let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                ensure_init();
                // SAFETY: guard.device is non-null in this branch, is the previously opened owned handle, and is released under LIBMTP_LOCK before being reset to null below.
                unsafe {
                    LIBMTP_Release_Device(guard.device);
                }
                guard.device = ptr::null_mut();
            }

            // Product UX: green profile + Connect must work even when Nautilus
            // already claimed the phone. Soft-release workers + SIGSTOP volume
            // monitors for the open window so gvfs cannot re-claim mid-Detect.
            let open_with_release =
                |device_id: &str| -> Result<(*mut LibmtpMtpDevice, String), ProviderError> {
                    let stopped = release_gvfs_mtp_claim(Some(device_id));
                    // Re-kill workers immediately under the libmtp lock, then open.
                    let result = {
                        let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                        signal_processes_matching(GVFS_MTP_WORKER_NAMES, libc::SIGTERM);
                        open_raw_by_id_locked(device_id)
                    };
                    resume_gvfs_mtp_monitors(&stopped);
                    result
                };

            let (device, display) = match open_with_release(&id) {
                Ok(pair) => pair,
                Err(e) if is_busy_connection_error(&e) => {
                    // Only retry when something else still holds the node or a
                    // gvfs worker is alive. A free-but-wedged phone (PTP_ERROR_IO
                    // after libmtp USB reset) must not get a second open attempt:
                    // that re-resets USB and leaves Android unusable until unplug.
                    let still_contended = parse_device_id(&id)
                        .map(|(bus, dev)| {
                            usb_node_has_foreign_holders(bus, dev)
                                || processes_matching_present(GVFS_MTP_WORKER_NAMES)
                        })
                        .unwrap_or(false);
                    if still_contended {
                        tracing::info!(
                            target: "mtp",
                            "MTP open busy with holders still present; retrying gvfs release once"
                        );
                        open_with_release(&id)?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };

            guard.device = device;
            guard.device_id = Some(id);
            guard.display_name = Some(display);
            Ok(())
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP open join: {e}")))?
    }

    async fn close(&mut self) -> Result<(), ProviderError> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if !guard.device.is_null() {
                let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                ensure_init();
                // SAFETY: guard.device is non-null in this branch, is our owned open handle, and is released under LIBMTP_LOCK before being reset to null below.
                unsafe {
                    LIBMTP_Release_Device(guard.device);
                }
                guard.device = ptr::null_mut();
            }
            guard.device_id = None;
            guard.display_name = None;
            Ok(())
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP close join: {e}")))?
    }

    fn is_open(&self) -> bool {
        self.lock_inner()
            .map(|g| !g.device.is_null())
            .unwrap_or(false)
    }

    fn device_display_name(&self) -> Option<String> {
        self.lock_inner().ok().and_then(|g| g.display_name.clone())
    }

    async fn list_storages(&mut self) -> Result<Vec<MtpStorage>, ProviderError> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if guard.device.is_null() {
                return Err(ProviderError::NotConnected);
            }
            let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            list_storages_on_locked(guard.device)
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP list_storages join: {e}")))?
    }

    async fn list_objects(
        &mut self,
        parent: Option<&MtpObjectId>,
        storage_id: Option<&str>,
    ) -> Result<Vec<MtpObject>, ProviderError> {
        let parent = parent.cloned();
        let storage_id = storage_id.map(|s| s.to_string());
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if guard.device.is_null() {
                return Err(ProviderError::NotConnected);
            }
            let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            list_objects_on_locked(guard.device, parent.as_ref(), storage_id.as_deref())
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP list_objects join: {e}")))?
    }

    async fn get_object(
        &mut self,
        id: &MtpObjectId,
        dest: Arc<MtpDestination>,
        on_progress: Option<MtpProgress>,
    ) -> Result<(), ProviderError> {
        let handle = parse_handle(&id.handle)?;
        if id.handle.starts_with("storage:") {
            return Err(ProviderError::InvalidPath(
                "cannot download a storage root".into(),
            ));
        }
        let dest_c = CString::new(dest.path().to_string_lossy().as_bytes()).map_err(|_| {
            ProviderError::InvalidPath("destination path contains interior NUL".into())
        })?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _dest = dest;
            let guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if guard.device.is_null() {
                return Err(ProviderError::NotConnected);
            }
            ensure_init();
            let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: guard.device is checked non-null under LIBMTP_LOCK, dest_c is a live NUL-terminated CString for the call, and cb/data come from run_with_progress.
            let rc = run_with_progress(on_progress, |cb, data| unsafe {
                LIBMTP_Get_File_To_File(guard.device, handle, dest_c.as_ptr(), cb, data)
            });
            if rc != 0 {
                let msg = device_error_message(guard.device);
                return Err(ProviderError::TransferFailed(format!(
                    "MTP download failed: {msg}"
                )));
            }
            Ok(())
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP get_object join: {e}")))?
    }

    async fn send_object(
        &mut self,
        parent: Option<&MtpObjectId>,
        storage_id: &str,
        src: &Path,
        name: &str,
        on_progress: Option<MtpProgress>,
    ) -> Result<MtpObjectId, ProviderError> {
        let storage = parse_storage_id(storage_id)?;
        let parent_id = match parent {
            None => LIBMTP_FILES_AND_FOLDERS_ROOT,
            Some(p) if p.handle.starts_with("storage:") => LIBMTP_FILES_AND_FOLDERS_ROOT,
            Some(p) => parse_handle(&p.handle)?,
        };
        let meta = std::fs::metadata(src).map_err(ProviderError::IoError)?;
        let filesize = meta.len();
        let src_c = CString::new(src.to_string_lossy().as_bytes())
            .map_err(|_| ProviderError::InvalidPath("source path contains interior NUL".into()))?;
        let name_c = CString::new(name.as_bytes())
            .map_err(|_| ProviderError::InvalidPath("object name contains interior NUL".into()))?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if guard.device.is_null() {
                return Err(ProviderError::NotConnected);
            }
            ensure_init();
            let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());

            let file = new_upload_file(&name_c, filesize, parent_id, storage)?;

            // SAFETY: guard.device is checked non-null under LIBMTP_LOCK, src_c is a live NUL-terminated CString, and file is the checked non-null initialized LIBMTP_new_file_t.
            let rc = run_with_progress(on_progress, |cb, data| unsafe {
                LIBMTP_Send_File_From_File(guard.device, src_c.as_ptr(), file, cb, data)
            });

            let result = if rc != 0 {
                let msg = device_error_message(guard.device);
                if msg.to_ascii_lowercase().contains("full") || rc == LIBMTP_ERROR_STORAGE_FULL {
                    Err(ProviderError::TransferFailed(format!(
                        "MTP upload failed (storage full?): {msg}"
                    )))
                } else {
                    Err(ProviderError::TransferFailed(format!(
                        "MTP upload failed: {msg}"
                    )))
                }
            } else {
                // SAFETY: file was checked non-null above and Send_File_From_File succeeded in this branch, so libmtp has written item_id; still under LIBMTP_LOCK.
                let item_id = unsafe { (*file).item_id };
                Ok(MtpObjectId {
                    storage_id: storage.to_string(),
                    handle: item_id.to_string(),
                })
            };

            // SAFETY: file is the non-null LIBMTP_new_file_t pointer checked above, not yet destroyed, and its filename came from libc::strdup, which destroy_file_t releases with free().
            unsafe {
                LIBMTP_destroy_file_t(file);
            }
            result
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP send_object join: {e}")))?
    }

    async fn delete_object(&mut self, id: &MtpObjectId) -> Result<(), ProviderError> {
        if id.handle.starts_with("storage:") {
            return Err(ProviderError::NotSupported(
                "cannot delete a storage root".into(),
            ));
        }
        let handle = parse_handle(&id.handle)?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if guard.device.is_null() {
                return Err(ProviderError::NotConnected);
            }
            ensure_init();
            let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: guard.device is checked non-null under LIBMTP_LOCK, handle is parsed from the object id, and the device is still open for this call.
            let rc = unsafe { LIBMTP_Delete_Object(guard.device, handle) };
            if rc != 0 {
                let msg = device_error_message(guard.device);
                return Err(ProviderError::TransferFailed(format!(
                    "MTP delete failed: {msg}"
                )));
            }
            Ok(())
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP delete join: {e}")))?
    }

    async fn create_folder(
        &mut self,
        parent: Option<&MtpObjectId>,
        storage_id: &str,
        name: &str,
    ) -> Result<MtpObjectId, ProviderError> {
        let storage = parse_storage_id(storage_id)?;
        let parent_id = match parent {
            None => LIBMTP_FILES_AND_FOLDERS_ROOT,
            Some(p) if p.handle.starts_with("storage:") => LIBMTP_FILES_AND_FOLDERS_ROOT,
            Some(p) => parse_handle(&p.handle)?,
        };
        let name_c = CString::new(name.as_bytes())
            .map_err(|_| ProviderError::InvalidPath("folder name contains interior NUL".into()))?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let guard = inner
                .lock()
                .map_err(|_| ProviderError::TransferFailed("MTP session lock poisoned".into()))?;
            if guard.device.is_null() {
                return Err(ProviderError::NotConnected);
            }
            ensure_init();
            let _g = LIBMTP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let id = with_mutable_c_name(name_c, |name| {
                // SAFETY: guard.device is checked non-null under LIBMTP_LOCK; name is the live, NUL-terminated, exclusively owned buffer with_mutable_c_name lends for this call, so libmtp may rewrite it in place.
                unsafe { LIBMTP_Create_Folder(guard.device, name, parent_id, storage) }
            });
            if id == 0 {
                let msg = device_error_message(guard.device);
                return Err(ProviderError::TransferFailed(format!(
                    "MTP create folder failed: {msg}"
                )));
            }
            Ok(MtpObjectId {
                storage_id: storage.to_string(),
                handle: id.to_string(),
            })
        })
        .await
        .map_err(|e| ProviderError::TransferFailed(format!("MTP create_folder join: {e}")))?
    }
}

/// A `LIBMTP_file_t` describing an upload of `name`. `LIBMTP_destroy_file_t`
/// releases `filename` with C `free()`, so the name is copied onto the C heap
/// with `strdup`, never handed over from Rust's allocator (`CString::into_raw`).
/// The caller owns the result and releases it with `LIBMTP_destroy_file_t`.
fn new_upload_file(
    name: &CStr,
    filesize: u64,
    parent_id: u32,
    storage: u32,
) -> Result<*mut LibmtpFile, ProviderError> {
    // SAFETY: LIBMTP_new_file_t takes no arguments and has no pointer preconditions; the result is null-checked immediately below before any use.
    let file = unsafe { LIBMTP_new_file_t() };
    if file.is_null() {
        return Err(ProviderError::TransferFailed(
            "LIBMTP_new_file_t returned null".into(),
        ));
    }
    // SAFETY: name is a live NUL-terminated C string; strdup only reads it.
    let filename = unsafe { libc::strdup(name.as_ptr()) };
    if filename.is_null() {
        // SAFETY: file is the non-null LIBMTP_new_file_t pointer checked above, not yet handed to libmtp, and its filename is still null, so destroy_file_t frees only the struct.
        unsafe { LIBMTP_destroy_file_t(file) };
        return Err(ProviderError::TransferFailed(
            "out of memory copying the MTP file name".into(),
        ));
    }
    // SAFETY: file was checked non-null above and is exclusively owned here; only its plain fields are written.
    unsafe {
        (*file).filename = filename;
        (*file).filesize = filesize;
        (*file).filetype = LIBMTP_FILETYPE_UNKNOWN;
        (*file).parent_id = parent_id;
        (*file).storage_id = storage;
        (*file).next = ptr::null_mut();
    }
    Ok(file)
}

/// Lends `call` the name as an owned, mutable, NUL-terminated buffer:
/// `LIBMTP_Create_Folder` takes a non-const `char *` and, on devices limited to
/// 7-bit names, rewrites it in place, so it must never point into a `CString`.
fn with_mutable_c_name<R>(name: CString, call: impl FnOnce(*mut c_char) -> R) -> R {
    let mut buf = name.into_bytes_with_nul();
    call(buf.as_mut_ptr().cast::<c_char>())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pids `request_fuser_holder_sigterms` asks to signal for `stdout`,
    /// recorded instead of sent.
    fn fuser_sigterm_requests(stdout: &str, self_pid: u32) -> Vec<libc::pid_t> {
        let mut sent = Vec::new();
        request_fuser_holder_sigterms(stdout, self_pid, |raw_pid| sent.push(raw_pid));
        sent
    }

    #[test]
    fn fuser_holders_get_sigterm_except_self_zero_and_wrapping_pids() {
        let self_pid = 4242;
        assert_eq!(
            fuser_sigterm_requests(" 1234  77\n", self_pid),
            vec![1234, 77]
        );
        assert_eq!(
            fuser_sigterm_requests(&libc::pid_t::MAX.to_string(), self_pid),
            vec![libc::pid_t::MAX]
        );
        assert!(
            fuser_sigterm_requests("4242", self_pid).is_empty(),
            "never our own pid"
        );
        assert!(
            fuser_sigterm_requests("0", self_pid).is_empty(),
            "0 is our own group"
        );
        assert!(
            fuser_sigterm_requests(&(libc::pid_t::MAX as u32 + 1).to_string(), self_pid).is_empty(),
            "pid_t::MAX + 1 would wrap to a negative group id"
        );
        assert!(
            fuser_sigterm_requests(&u32::MAX.to_string(), self_pid).is_empty(),
            "u32::MAX would wrap to -1, every signalable process"
        );
        assert!(fuser_sigterm_requests("1234m abc", self_pid).is_empty());
        assert_eq!(
            fuser_sigterm_requests("0 4242 4294967295 1234 2147483648 77", self_pid),
            vec![1234, 77],
            "mixed output keeps only the single foreign processes, in order"
        );
    }

    #[test]
    fn an_upload_file_owns_a_c_heap_copy_of_its_name() {
        let name = CString::new("photo.jpg").unwrap();
        let file = new_upload_file(&name, 12, 7, 0x0001_0001).expect("file_t");
        // SAFETY: file is the live LIBMTP_file_t new_upload_file returned; it is destroyed exactly once, at the end.
        unsafe {
            assert_ne!(
                (*file).filename.cast_const(),
                name.as_ptr(),
                "a copy, not the CString"
            );
            assert_eq!(CStr::from_ptr((*file).filename), name.as_c_str());
            assert_eq!((*file).filesize, 12);
            assert_eq!((*file).parent_id, 7);
            assert_eq!((*file).storage_id, 0x0001_0001);
            // libmtp releases filename with free(): this is the call the
            // strdup allocation has to satisfy.
            LIBMTP_destroy_file_t(file);
        }
    }

    #[test]
    fn a_folder_name_buffer_can_be_rewritten_in_place() {
        // Mimics libmtp's 7-bit rewrite: replace every non-ASCII byte through
        // the lent pointer and shorten the name, all inside the buffer.
        let rewritten = with_mutable_c_name(CString::new("caf\u{e9}").unwrap(), |name| {
            // SAFETY: name is the live NUL-terminated buffer with_mutable_c_name lends; every write stays inside it, before its NUL.
            unsafe {
                let len = libc::strlen(name);
                let mut out = 0;
                for i in 0..len {
                    let byte = *name.add(i) as u8;
                    if byte.is_ascii() {
                        *name.add(out) = byte as c_char;
                        out += 1;
                    }
                }
                *name.add(out) = 0;
                CStr::from_ptr(name).to_owned()
            }
        });
        assert_eq!(rewritten.as_bytes(), b"caf");
        let unchanged = with_mutable_c_name(CString::new("Photos").unwrap(), |name| {
            // SAFETY: as above, read only.
            unsafe { CStr::from_ptr(name).to_owned() }
        });
        assert_eq!(unchanged.as_bytes(), b"Photos");
    }

    #[test]
    fn parse_device_id_roundtrip() {
        let (b, d) = parse_device_id("usb:1:12").unwrap();
        assert_eq!(b, 1);
        assert_eq!(d, 12);
        assert!(parse_device_id("nope").is_err());
        assert!(parse_device_id("usb:x:y").is_err());
    }

    #[test]
    fn gvfs_mtp_mount_name_detects_scheme() {
        assert!(is_gvfs_mtp_mount_name("mtp:host=Sony_XQ-DQ54_QV770LUNJD"));
        assert!(is_gvfs_mtp_mount_name("mtp:host=%5Busb%3A005%2C019%5D"));
        assert!(is_gvfs_mtp_mount_name("gphoto2:host=camera"));
        assert!(is_gvfs_mtp_mount_name("MTP:host=upper"));
        assert!(!is_gvfs_mtp_mount_name("sftp:host=nas"));
        assert!(!is_gvfs_mtp_mount_name("smb-share:server=x"));
    }

    #[test]
    fn busy_error_classifier() {
        assert!(is_busy_connection_error(&ProviderError::ConnectionFailed(
            "failed to open MTP device (busy, unauthorized, or not in MTP mode). AeroFTP tried to release the system file manager mount; close any remaining MTP client and retry.".into()
        )));
        assert!(is_busy_connection_error(&ProviderError::ConnectionFailed(
            "MTP device is busy (another program such as a file manager may have it open).".into()
        )));
        assert!(!is_busy_connection_error(&ProviderError::ConnectionFailed(
            "not in MTP mode / phone locked".into()
        )));
        assert!(!is_busy_connection_error(&ProviderError::NotFound(
            "no device".into()
        )));
    }

    #[test]
    fn process_exe_basename_match_is_exact_not_cmdline_substring() {
        // Self is never a gvfs MTP binary; basename match must not false-positive
        // on processes whose cmdline merely *mentions* those names.
        let self_pid = std::process::id() as i32;
        assert!(!process_exe_basename_matches(
            self_pid,
            GVFS_MTP_PROCESS_NAMES
        ));
        // PID 1 exists and is not gvfsd-mtp on a normal Linux host.
        assert!(!process_exe_basename_matches(1, GVFS_MTP_PROCESS_NAMES));
    }

    #[tokio::test]
    async fn list_devices_does_not_panic() {
        let b = LinuxLibmtpBackend::new();
        // May be empty (no phone) or populated; must not panic.
        let result = b.list_devices().await;
        assert!(result.is_ok(), "list_devices err: {result:?}");
    }

    #[test]
    fn usb_iproduct_for_prefers_sysfs_product_over_stale_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let node = dir.path().join("5-1");
        std::fs::create_dir(&node).expect("mkdir node");
        // Sony Xperia 1 V ground-truth: VID 0FCE PID 020D iProduct XQ-DQ54.
        std::fs::write(node.join("idVendor"), "0fce\n").unwrap();
        std::fs::write(node.join("idProduct"), "020d\n").unwrap();
        std::fs::write(node.join("product"), "XQ-DQ54\n").unwrap();
        std::fs::write(node.join("manufacturer"), "Sony\n").unwrap();
        std::fs::write(node.join("serial"), "QV770LUNJD\n").unwrap();
        // Interface sibling must be ignored (no idVendor).
        let iface = dir.path().join("5-1:1.0");
        std::fs::create_dir(&iface).unwrap();

        let got = usb_iproduct_for(0x0fce, 0x020d, Some("QV770LUNJD"), dir.path());
        assert_eq!(got.as_deref(), Some("Sony XQ-DQ54"));

        // Serial mismatch still falls back to VID/PID hit.
        let weak = usb_iproduct_for(0x0fce, 0x020d, Some("OTHER"), dir.path());
        assert_eq!(weak.as_deref(), Some("Sony XQ-DQ54"));

        // No serial filter still matches.
        let any = usb_iproduct_for(0x0fce, 0x020d, None, dir.path());
        assert_eq!(any.as_deref(), Some("Sony XQ-DQ54"));

        // Wrong VID → None.
        assert!(usb_iproduct_for(0x18d1, 0x020d, None, dir.path()).is_none());
    }

    #[test]
    fn usb_iproduct_for_product_only_when_no_manufacturer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let node = dir.path().join("1-2");
        std::fs::create_dir(&node).unwrap();
        std::fs::write(node.join("idVendor"), "18D1\n").unwrap(); // uppercase hex
        std::fs::write(node.join("idProduct"), "4EE1\n").unwrap();
        std::fs::write(node.join("product"), "Pixel 7\n").unwrap();
        // no manufacturer file
        let got = usb_iproduct_for(0x18d1, 0x4ee1, None, dir.path());
        assert_eq!(got.as_deref(), Some("Pixel 7"));
    }
}
