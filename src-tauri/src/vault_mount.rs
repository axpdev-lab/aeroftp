//! Ephemeral, READ-ONLY mounts of UNLOCKED vaults (AeroMount Deliverable B,
//! #322 Ehud idea #1).
//!
//! The FUSE engine lives in the `aeroftp-cli` binary, so the GUI mounts an
//! unlocked vault by spawning `aeroftp-cli mount-vault` exactly like the remote
//! AeroMount spawns `aeroftp-cli mount`. The decisive difference: a vault mount
//! cannot outlive the in-memory keys, so it is EPHEMERAL and session-bound:
//!
//! - The vault password is handed to the child over its STDIN pipe (never argv,
//!   never persisted); the child unlocks the vault in its own memory and the
//!   provider is READ-ONLY.
//! - Mounts auto-unmount on vault lock / app quit: the GUI calls [`stop`] from
//!   `cryptomator_lock`, from the `.aerovault` browse-close path, and [`stop_all`]
//!   on app exit. `kill_on_drop(true)` is a backstop if the GUI dies.
//! - The mountpoint is a private `0700` directory under the runtime/cache dir, no
//!   `allow_other`; it is removed on unmount.
//!
//! Linux only for now (the FUSE engine is `#[cfg(target_os = "linux")]`); the
//! Windows WebDAV-bridge path for vaults is deferred (it would expose plaintext
//! over a loopback WebDAV server).

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;

#[cfg(target_os = "linux")]
use crate::mount_manager::locate_cli;

enum VaultChild {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Process(Box<tokio::process::Child>),
    #[cfg(test)]
    NeverResolves(Arc<std::sync::atomic::AtomicUsize>),
    #[cfg(test)]
    ExitsImmediately,
}

impl VaultChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            VaultChild::Process(c) => c.try_wait(),
            #[cfg(test)]
            VaultChild::NeverResolves(_) | VaultChild::ExitsImmediately => Ok(None),
        }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            VaultChild::Process(c) => c.wait().await,
            #[cfg(test)]
            VaultChild::NeverResolves(_) => std::future::pending().await,
            #[cfg(test)]
            VaultChild::ExitsImmediately => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    Ok(std::process::ExitStatus::from_raw(0))
                }
                #[cfg(windows)]
                {
                    use std::os::windows::process::ExitStatusExt;
                    Ok(std::process::ExitStatus::from_raw(0))
                }
            }
        }
    }

    fn start_kill(&mut self) -> std::io::Result<()> {
        match self {
            VaultChild::Process(c) => c.start_kill(),
            #[cfg(test)]
            VaultChild::NeverResolves(kills) => {
                kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            #[cfg(test)]
            VaultChild::ExitsImmediately => Ok(()),
        }
    }
}

struct ActiveVaultMount {
    child: VaultChild,
    mountpoint: PathBuf,
    // Entries are only created by the Linux `start`; these fields carry the
    // cfg of the code that reads them.
    #[cfg(target_os = "linux")]
    kind: String,
    #[cfg(target_os = "linux")]
    display_name: String,
    #[cfg(unix)]
    pid: u32,
    teardown_failed: bool,
    exited: bool,
}

static VAULT_MOUNTS: LazyLock<AsyncMutex<HashMap<String, Arc<AsyncMutex<ActiveVaultMount>>>>> =
    LazyLock::new(|| AsyncMutex::new(HashMap::new()));

/// Keys currently inside `vault_mount::start`. Lock order everywhere:
/// `VAULT_MOUNTS -> STARTING_KEYS`. Reserving a key before spawning prevents
/// an overlapping start from displacing a working child (7Aa1Q5), and checking
/// `VAULT_MOUNTS` together with `IN_FLIGHT_STARTS` under `VAULT_MOUNTS` makes
/// `stop_all` race-free against late startup retention (7AavJ_, 7Aa1Q-).
#[cfg(any(target_os = "linux", test))]
static STARTING_KEYS: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Count of in-flight `vault_mount::start` calls that have reserved a key and
/// may still spawn or publish a child. Updated under `VAULT_MOUNTS` on reserve
/// and drop so `stop_all` observes map state and count atomically (7AaE9B,
/// 7AavJ_, 7Aa1Q-).
static IN_FLIGHT_STARTS: LazyLock<tokio::sync::watch::Sender<usize>> =
    LazyLock::new(|| tokio::sync::watch::channel(0).0);

#[cfg(any(target_os = "linux", test))]
struct InFlightStartGuard {
    key: String,
    released: bool,
}

#[cfg(any(target_os = "linux", test))]
impl InFlightStartGuard {
    /// Reserve `key` under `VAULT_MOUNTS -> STARTING_KEYS` before spawning so
    /// an overlapping start for the same vault key cannot race or displace a
    /// working mount (7Aa1Q5).
    async fn reserve(key: String) -> Result<Self, String> {
        let _active = VAULT_MOUNTS.lock().await;
        let mut starting = STARTING_KEYS.lock().unwrap_or_else(|p| p.into_inner());
        if !starting.insert(key.clone()) {
            return Err("Vault mount startup is already in progress".to_string());
        }
        IN_FLIGHT_STARTS.send_modify(|n| *n += 1);
        Ok(Self {
            key,
            released: false,
        })
    }

    /// Release reservation while the caller ALREADY holds `VAULT_MOUNTS`.
    fn release_under_vault_lock(&mut self) {
        if !self.released {
            self.released = true;
            STARTING_KEYS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.key);
            IN_FLIGHT_STARTS.send_modify(|n| *n = n.saturating_sub(1));
        }
    }
}

#[cfg(any(target_os = "linux", test))]
impl Drop for InFlightStartGuard {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            STARTING_KEYS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.key);
            IN_FLIGHT_STARTS.send_modify(|n| *n = n.saturating_sub(1));
        }
    }
}

/// Terminate an unpublished startup child; if termination does not confirm exit
/// within the bounded deadlines, retain the entry in `VAULT_MOUNTS` with
/// `teardown_failed = true` (without replacing any existing mount) and release
/// `start_guard` under the SAME `VAULT_MOUNTS` lock so `stop_all` can never
/// miss the retained child (7AaEWt, 7Aa1Q5, 7AavJ_, 7Aa1Q-).
#[cfg(any(target_os = "linux", test))]
async fn terminate_or_retain_failed_startup(
    key: String,
    mut entry: ActiveVaultMount,
    start_guard: &mut InFlightStartGuard,
) {
    if terminate(&mut entry).await {
        let _ = std::fs::remove_dir(&entry.mountpoint);
        let _active = VAULT_MOUNTS.lock().await;
        start_guard.release_under_vault_lock();
    } else {
        entry.teardown_failed = true;
        let mut active = VAULT_MOUNTS.lock().await;
        active
            .entry(key)
            .or_insert_with(|| Arc::new(AsyncMutex::new(entry)));
        start_guard.release_under_vault_lock();
    }
}

#[cfg(test)]
static TEST_VAULT_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));

/// Publish a freshly attached vault mount only if `exiting` has NOT been raised
/// while acquiring `VAULT_MOUNTS`, guaranteeing that a start overlapping app
/// quit can never publish a surviving child after `stop_all` snapshots the map
/// (CodeRabbit review 6213152952, vault_mount.rs:373).
#[cfg(any(target_os = "linux", test))]
async fn publish_vault_mount_with_exiting(
    key: String,
    entry: ActiveVaultMount,
    exiting: &std::sync::atomic::AtomicBool,
) -> Result<(), ActiveVaultMount> {
    let mut active = VAULT_MOUNTS.lock().await;
    if exiting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(entry);
    }
    active.insert(key, Arc::new(AsyncMutex::new(entry)));
    Ok(())
}

/// A live vault mount, surfaced to the GUI.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct VaultMountInfo {
    /// Stable key (Cryptomator `vault_id` or the `.aerovault` path).
    pub key: String,
    pub mountpoint: String,
    pub kind: String,
    pub display_name: String,
    pub pid: u32,
}

/// Reduce an arbitrary key to a safe single path segment for the mountpoint dir.
/// Only the Linux FUSE mount path uses this; kept under `test` so its unit test
/// builds on every platform.
#[cfg(any(target_os = "linux", test))]
fn sanitize(key: &str) -> String {
    let s: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let trimmed = s.trim_matches('_');
    let base = if trimmed.is_empty() { "vault" } else { trimmed };
    // Bound the length so a long path-key cannot blow past NAME_MAX.
    base.chars().take(48).collect()
}

/// Base directory for ephemeral vault mountpoints (`0700`). Prefers the per-user
/// runtime dir (tmpfs, auto-cleaned at logout); falls back to `~/.cache`.
#[cfg(target_os = "linux")]
fn mount_base_dir() -> Result<PathBuf, String> {
    let base = if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        if !rt.is_empty() {
            PathBuf::from(rt).join("aeroftp-aeromount")
        } else {
            cache_fallback()?
        }
    } else {
        cache_fallback()?
    };
    std::fs::create_dir_all(&base).map_err(|e| format!("create mount base: {e}"))?;
    set_private(&base);
    Ok(base)
}

#[cfg(target_os = "linux")]
fn cache_fallback() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME not set".to_string())?;
    Ok(PathBuf::from(home).join(".cache/aeroftp/aeromount"))
}

#[cfg(target_os = "linux")]
fn set_private(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
}

/// Create a fresh empty `0700` mountpoint for `key`, clearing any stale leftover
/// (an empty dir from a previous, already-dead mount).
#[cfg(target_os = "linux")]
fn make_mountpoint(key: &str) -> Result<PathBuf, String> {
    use sha2::{Digest, Sha256};
    // Append a short hash of the FULL key so two distinct keys that sanitize to
    // the same prefix cannot collide onto one mountpoint (which would make
    // `is_mounted` report one vault's live mount as another's).
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    let name = format!("{}_{}", sanitize(key), &digest[..12]);
    let dir = mount_base_dir()?.join(name);
    if dir.exists() {
        // Only remove if empty (never clobber a live mount's contents).
        let _ = std::fs::remove_dir(&dir);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("create mountpoint: {e}"))?;
    set_private(&dir);
    Ok(dir)
}

/// True if `path` is currently a mountpoint, per `/proc/mounts`.
#[cfg(target_os = "linux")]
fn is_mounted(path: &std::path::Path) -> bool {
    let want = path.to_string_lossy();
    if let Ok(contents) = std::fs::read_to_string("/proc/mounts") {
        for line in contents.lines() {
            // fields: dev mountpoint fstype ... (mountpoint may be octal-escaped,
            // but our sanitized path has no spaces/specials, so a direct compare
            // is sufficient here).
            let mut it = line.split_whitespace();
            let _dev = it.next();
            if let Some(mp) = it.next() {
                if mp == want {
                    return true;
                }
            }
        }
    }
    false
}

/// Start an ephemeral read-only mount of an unlocked vault.
///
/// `kind` is `"cryptomator"` or `"aerovault"`; `vault_path` is the vault dir or
/// container file; `password` is forwarded to the child over stdin (empty = the
/// plaintext `.aerozip` lane for `aerovault`). Idempotent: if `key` is already
/// mounted, returns the existing mount.
#[cfg(target_os = "linux")]
pub async fn start(
    key: String,
    kind: String,
    vault_path: String,
    password: String,
    display_name: String,
) -> Result<VaultMountInfo, String> {
    use tokio::io::AsyncWriteExt;

    if kind != "cryptomator" && kind != "aerovault" {
        return Err(format!("Unknown vault kind: {kind}"));
    }
    // Track and reserve this key BEFORE checking EXITING and BEFORE spawning so
    // an overlapping start for the same key cannot displace a working mount and
    // stop_all waits for us to publish or terminate any child (7AaE9B, 7Aa1Q5).
    let mut in_flight_start = InFlightStartGuard::reserve(key.clone()).await?;
    if crate::EXITING.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("Application is quitting".to_string());
    }

    {
        let existing = {
            let active = VAULT_MOUNTS.lock().await;
            active.get(&key).cloned()
        };
        if let Some(entry_arc) = existing {
            let mut m = entry_arc.lock().await;
            if m.exited {
                // Concurrent stop finished while we waited; fall through to fresh start.
            } else if m.teardown_failed {
                if !matches!(m.child.try_wait(), Ok(Some(_))) {
                    return Err(
                        "Previous vault mount failed to stop and is still running".to_string()
                    );
                }
                m.exited = true;
                let stale_mp = m.mountpoint.clone();
                drop(m);
                let mut active = VAULT_MOUNTS.lock().await;
                if active
                    .get(&key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &entry_arc))
                {
                    active.remove(&key);
                }
                let _ = std::fs::remove_dir(&stale_mp);
            } else {
                return Ok(VaultMountInfo {
                    key: key.clone(),
                    mountpoint: m.mountpoint.to_string_lossy().to_string(),
                    kind: m.kind.clone(),
                    display_name: m.display_name.clone(),
                    pid: m.pid,
                });
            }
        }
    }

    let mountpoint = make_mountpoint(&key)?;
    if is_mounted(&mountpoint) {
        return Err(format!(
            "Vault mountpoint {} is still mounted",
            mountpoint.display()
        ));
    }
    let cli = locate_cli()?;

    let mut cmd = tokio::process::Command::new(&cli);
    cmd.arg("mount-vault")
        .arg(&mountpoint)
        .arg("--kind")
        .arg(&kind)
        .arg("--vault-path")
        .arg(&vault_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn aeroftp-cli mount-vault: {e}"))?;

    // Hand the password to the child over stdin, then close it (EOF). The string
    // is written exactly (the CLI trims at most one trailing newline, which we do
    // not add), so the password round-trips byte-for-byte.
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(password.as_bytes()).await {
            let _ = child.start_kill();
            let _ = std::fs::remove_dir(&mountpoint);
            return Err(format!("Failed to send password to mount: {e}"));
        }
        let _ = stdin.shutdown().await; // close the pipe -> child sees EOF
    }
    drop(password);

    let pid = child.id().unwrap_or(0);

    // Wait for the FUSE session to attach, or for the child to exit early (e.g.
    // wrong password / bad vault). Poll up to ~8s, aborting promptly if app
    // quit begins while attaching (vault_mount.rs:373).
    let mut mounted = false;
    for _ in 0..80 {
        if crate::EXITING.load(std::sync::atomic::Ordering::SeqCst) {
            let doomed = ActiveVaultMount {
                child: VaultChild::Process(Box::new(child)),
                mountpoint: mountpoint.clone(),
                kind,
                display_name,
                pid,
                teardown_failed: false,
                exited: false,
            };
            terminate_or_retain_failed_startup(key, doomed, &mut in_flight_start).await;
            return Err("Application is quitting".to_string());
        }
        if let Ok(Some(status)) = child.try_wait() {
            // Child exited before mounting: surface its stderr.
            let mut msg = format!("mount exited early (status {status})");
            if let Some(mut err) = child.stderr.take() {
                use tokio::io::AsyncReadExt;
                let mut buf = String::new();
                let _ = err.read_to_string(&mut buf).await;
                let buf = buf.trim();
                if !buf.is_empty() {
                    msg = buf.lines().last().unwrap_or(buf).to_string();
                }
            }
            let _ = std::fs::remove_dir(&mountpoint);
            return Err(msg);
        }
        if is_mounted(&mountpoint) {
            mounted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    if !mounted {
        let doomed = ActiveVaultMount {
            child: VaultChild::Process(Box::new(child)),
            mountpoint: mountpoint.clone(),
            kind,
            display_name,
            pid,
            teardown_failed: false,
            exited: false,
        };
        terminate_or_retain_failed_startup(key, doomed, &mut in_flight_start).await;
        return Err("Mount did not attach in time".to_string());
    }

    let info = VaultMountInfo {
        key: key.clone(),
        mountpoint: mountpoint.to_string_lossy().to_string(),
        kind: kind.clone(),
        display_name: display_name.clone(),
        pid,
    };
    let entry = ActiveVaultMount {
        child: VaultChild::Process(Box::new(child)),
        mountpoint: mountpoint.clone(),
        kind,
        display_name,
        pid,
        teardown_failed: false,
        exited: false,
    };
    if let Err(rejected) =
        publish_vault_mount_with_exiting(key.clone(), entry, &crate::EXITING).await
    {
        terminate_or_retain_failed_startup(key, rejected, &mut in_flight_start).await;
        return Err("Application is quitting".to_string());
    }
    {
        let _active = VAULT_MOUNTS.lock().await;
        in_flight_start.release_under_vault_lock();
    }
    Ok(info)
}

#[cfg(not(target_os = "linux"))]
pub async fn start(
    _key: String,
    _kind: String,
    _vault_path: String,
    _password: String,
    _display_name: String,
) -> Result<VaultMountInfo, String> {
    Err("Mounting an unlocked vault is only supported on Linux for now".to_string())
}

/// Stop and unmount the vault mount for `key` (no-op if not mounted). Graceful
/// SIGTERM first (the CLI unmounts cleanly), then force-kill, then remove the
/// mountpoint directory. If the child still has not exited after both bounded
/// waits, keep the entry tracked so a later `stop` can retry and return `Err`.
pub async fn stop(key: &str) -> Result<(), String> {
    stop_with_terminator(key, |entry| Box::pin(terminate(entry))).await
}

async fn stop_with_terminator<F>(key: &str, terminate_fn: F) -> Result<(), String>
where
    F: for<'a> FnOnce(
        &'a mut ActiveVaultMount,
    )
        -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>,
{
    // Keep the entry in VAULT_MOUNTS while teardown runs so a concurrent stop
    // serializes on the entry mutex instead of observing a missing key and
    // returning Ok while the first teardown is still waiting.
    let entry_arc = {
        let active = VAULT_MOUNTS.lock().await;
        active.get(key).cloned()
    };
    let Some(entry_arc) = entry_arc else {
        return Ok(());
    };
    let mut entry = entry_arc.lock().await;
    if entry.exited {
        return Ok(());
    }
    let exited = if entry.teardown_failed && matches!(entry.child.try_wait(), Ok(Some(_))) {
        true
    } else {
        terminate_fn(&mut entry).await
    };
    if !exited {
        entry.teardown_failed = true;
        return Err(
            "Vault mount process did not exit in time; retry stop before remounting".to_string(),
        );
    }
    entry.exited = true;
    let mp = entry.mountpoint.clone();
    drop(entry);
    let mut active = VAULT_MOUNTS.lock().await;
    if active
        .get(key)
        .is_some_and(|cur| Arc::ptr_eq(cur, &entry_arc))
    {
        active.remove(key);
    }
    let _ = std::fs::remove_dir(&mp);
    Ok(())
}

/// Stop every active vault mount (app quit). Loops until no unattempted entry
/// remains in `VAULT_MOUNTS` AND all in-flight `start` calls have settled, so
/// an unpublished child starting concurrently with quit can never survive
/// process exit (vault_mount.rs:373, 7AaE9B). Failed teardowns stay tracked in
/// `VAULT_MOUNTS` and return `Err(failures)` so quit stays retryable without
/// disturbing mounts that already stopped.
pub async fn stop_all() -> Result<(), Vec<String>> {
    const IN_FLIGHT_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
    let mut failures = Vec::new();
    let mut failed_keys = std::collections::HashSet::new();
    let mut waited_in_flight = false;
    loop {
        // Snapshot unattempted entries AND inspect `IN_FLIGHT_STARTS` under the
        // SAME `VAULT_MOUNTS` lock so an insertion + guard release between the
        // map snapshot and count read can never be missed (7AavJ_, 7Aa1Q-).
        let (entries, wait_rx) = {
            let active = VAULT_MOUNTS.lock().await;
            let entries: Vec<(String, Arc<AsyncMutex<ActiveVaultMount>>)> = active
                .iter()
                .filter(|(k, _)| !failed_keys.contains(*k))
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            if entries.is_empty() {
                let rx = IN_FLIGHT_STARTS.subscribe();
                if *rx.borrow() == 0 {
                    (entries, None)
                } else {
                    (entries, Some(rx))
                }
            } else {
                (entries, None)
            }
        };
        if entries.is_empty() {
            let Some(mut rx) = wait_rx else {
                break;
            };
            if waited_in_flight {
                failures.push(
                    "Vault mount startup is still in progress; retry quit once it settles"
                        .to_string(),
                );
                break;
            }
            waited_in_flight = true;
            let drained =
                tokio::time::timeout(IN_FLIGHT_WAIT_TIMEOUT, rx.wait_for(|count| *count == 0))
                    .await;
            if drained.is_err() {
                failures.push("Vault mount startup did not settle in time; retry quit".to_string());
                break;
            }
            // Always loop back to take a fresh VAULT_MOUNTS snapshot after
            // observing zero in-flight starts (7AavJ_, 7Aa1Q-).
            continue;
        }
        for (key, entry_arc) in entries {
            let mut entry = entry_arc.lock().await;
            if entry.exited {
                drop(entry);
                let mut active = VAULT_MOUNTS.lock().await;
                if active
                    .get(&key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &entry_arc))
                {
                    active.remove(&key);
                }
                continue;
            }
            let exited = if entry.teardown_failed && matches!(entry.child.try_wait(), Ok(Some(_))) {
                true
            } else {
                terminate(&mut entry).await
            };
            if exited {
                entry.exited = true;
                let mp = entry.mountpoint.clone();
                drop(entry);
                let mut active = VAULT_MOUNTS.lock().await;
                if active
                    .get(&key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &entry_arc))
                {
                    active.remove(&key);
                }
                let _ = std::fs::remove_dir(&mp);
            } else {
                entry.teardown_failed = true;
                failed_keys.insert(key.clone());
                failures.push(format!(
                    "Vault mount '{}' did not exit in time; retry quit",
                    key
                ));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

/// Request the SIGTERM for a vault mount child through `send`, only when `pid`
/// names one single process: 0 and anything an `as` cast would wrap into a
/// process group never reach it.
#[cfg(unix)]
fn request_vault_mount_sigterm(pid: u32, send: impl FnOnce(libc::pid_t)) {
    if let Some(raw_pid) = crate::util::pid::single_process_pid(pid) {
        send(raw_pid);
    }
}

/// SIGTERM the child, wait up to 5s for a graceful FUSE unmount, then force-kill.
/// Returns `true` only when the child has actually exited.
async fn terminate(entry: &mut ActiveVaultMount) -> bool {
    #[cfg(unix)]
    request_vault_mount_sigterm(entry.pid, |raw_pid| {
        // SAFETY: request_vault_mount_sigterm passes only a pid in 1..=pid_t::MAX, so SIGTERM targets that one process, never a group; kill takes no pointers.
        unsafe {
            libc::kill(raw_pid, libc::SIGTERM);
        }
    });
    #[cfg(not(unix))]
    {
        let _ = entry.child.start_kill();
    }
    let waited = tokio::time::timeout(std::time::Duration::from_secs(5), entry.child.wait()).await;
    if matches!(waited, Ok(Ok(_))) {
        return true;
    }
    let _ = entry.child.start_kill();
    // Bound the post-kill wait too: stop_all runs terminate inside
    // block_on on the main thread during exit_app, and an unreaped child
    // would hang the quit forever with the window unresponsive.
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), entry.child.wait()).await,
        Ok(Ok(_))
    )
}

/// Open the mountpoint for `key` in the OS file manager.
pub async fn open_in_file_manager(key: &str) -> Result<(), String> {
    let entry_arc = {
        let active = VAULT_MOUNTS.lock().await;
        active
            .get(key)
            .cloned()
            .ok_or_else(|| "Vault is not mounted".to_string())?
    };
    let mp = {
        let entry = entry_arc.lock().await;
        if entry.exited {
            return Err("Vault is not mounted".to_string());
        }
        entry.mountpoint.clone()
    };
    #[cfg(target_os = "linux")]
    let result = std::process::Command::new("xdg-open").arg(&mp).spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&mp).spawn();
    #[cfg(windows)]
    let result = std::process::Command::new("explorer").arg(&mp).spawn();
    result
        .map(|_| ())
        .map_err(|e| format!("Failed to open file manager: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pids `request_vault_mount_sigterm` asks to signal, recorded instead of sent.
    #[cfg(unix)]
    fn vault_mount_sigterm_requests(pid: u32) -> Vec<libc::pid_t> {
        let mut sent = Vec::new();
        request_vault_mount_sigterm(pid, |raw_pid| sent.push(raw_pid));
        sent
    }

    #[cfg(unix)]
    #[test]
    fn a_vault_mount_stop_requests_sigterm_only_for_a_single_process_pid() {
        assert_eq!(vault_mount_sigterm_requests(4242), vec![4242]);
        assert_eq!(
            vault_mount_sigterm_requests(libc::pid_t::MAX as u32),
            vec![libc::pid_t::MAX]
        );
        assert!(
            vault_mount_sigterm_requests(0).is_empty(),
            "0 is our own group"
        );
        assert!(
            vault_mount_sigterm_requests(libc::pid_t::MAX as u32 + 1).is_empty(),
            "pid_t::MAX + 1 would wrap to a negative group id"
        );
        assert!(
            vault_mount_sigterm_requests(u32::MAX).is_empty(),
            "u32::MAX would wrap to -1, every signalable process"
        );
    }

    /// stop_all runs terminate inside block_on on the main thread during
    /// exit_app: a child that survives SIGKILL must not hang the quit. Every
    /// start_kill in terminate is followed by a bounded wait.
    #[test]
    fn terminate_bounds_every_post_kill_wait() {
        let src = include_str!("vault_mount.rs");
        let start = src.find("async fn terminate(").expect("terminate");
        let end = src[start..]
            .find("\n}\n")
            .map(|i| start + i)
            .expect("terminate body");
        let body = &src[start..end];
        assert!(
            !body.contains("let _ = entry.child.wait().await;"),
            "unbounded wait after start_kill in terminate"
        );
        let kills = body.matches("start_kill()").count();
        let bounded = body
            .matches("tokio::time::timeout(std::time::Duration::from_secs(5), entry.child.wait())")
            .count();
        assert!(kills >= 1, "terminate should still kill on timeout");
        assert_eq!(
            kills, bounded,
            "every start_kill must be followed by a bounded wait"
        );
    }

    #[test]
    fn sanitize_makes_one_safe_segment() {
        assert_eq!(
            sanitize("/home/u/My Vault.aerovault"),
            "home_u_My_Vault_aerovault"
        );
        assert_eq!(sanitize("////"), "vault");
        assert!(sanitize(&"x".repeat(200)).len() <= 48);
        assert!(!sanitize("a/b").contains('/'));
    }

    /// CodeRabbit #1685 (7ALiVO): if a vault mount child does not exit within
    /// both bounded waits, `stop` must return `Err` and keep the entry tracked
    /// so a later `start` cannot report success while the old child is still
    /// running, and a subsequent `stop` retry can clean it up.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stop_timeout_keeps_entry_blocks_start_and_allows_retry() {
        let _vault_test = TEST_VAULT_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let mp = dir.path().join("vault-mp");
        std::fs::create_dir_all(&mp).unwrap();
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().unwrap_or(0);
        let key = format!("vault-timeout-test-{}-{}", std::process::id(), pid);

        VAULT_MOUNTS.lock().await.insert(
            key.clone(),
            Arc::new(AsyncMutex::new(ActiveVaultMount {
                child: VaultChild::Process(Box::new(child)),
                mountpoint: mp.clone(),
                kind: "aerovault".to_string(),
                display_name: "Test Vault".to_string(),
                pid,
                teardown_failed: false,
                exited: false,
            })),
        );

        // Simulate both bounded waits timing out while the child is still alive.
        let stop_res = stop_with_terminator(&key, |_| Box::pin(async { false })).await;
        assert!(
            stop_res.is_err(),
            "stop must report failure when child did not exit"
        );
        {
            let active = VAULT_MOUNTS.lock().await;
            let kept_arc = active
                .get(&key)
                .cloned()
                .expect("entry must remain tracked after timed-out teardown");
            drop(active);
            let kept = kept_arc.lock().await;
            assert!(kept.teardown_failed);
            assert!(mp.exists(), "mountpoint dir must not be removed on failure");
        }

        // A subsequent start must fail rather than returning Ok while the old
        // child is still alive or claiming a mount the new child did not create.
        let start_res = start(
            key.clone(),
            "aerovault".to_string(),
            "/nonexistent.aerovault".to_string(),
            String::new(),
            "Test Vault".to_string(),
        )
        .await;
        assert!(
            start_res.is_err(),
            "start must not report success after a failed stop"
        );

        // Retrying stop terminates the child cleanly and removes the entry.
        let retry_res = stop(&key).await;
        assert!(retry_res.is_ok(), "retry stop failed: {retry_res:?}");
        assert!(
            !VAULT_MOUNTS.lock().await.contains_key(&key),
            "entry should be removed once child exits"
        );
    }

    /// CodeRabbit #1685 (7ALiVO follow-up): a concurrent `stop` while a first
    /// `stop` is awaiting termination must wait for the in-flight teardown
    /// rather than observing a missing map entry and returning Ok early.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn concurrent_stop_waits_for_in_flight_teardown() {
        let _vault_test = TEST_VAULT_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let mp = dir.path().join("vault-concurrent-mp");
        std::fs::create_dir_all(&mp).unwrap();
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().unwrap_or(0);
        let key = format!("vault-concurrent-test-{}-{}", std::process::id(), pid);

        VAULT_MOUNTS.lock().await.insert(
            key.clone(),
            Arc::new(AsyncMutex::new(ActiveVaultMount {
                child: VaultChild::Process(Box::new(child)),
                mountpoint: mp.clone(),
                kind: "aerovault".to_string(),
                display_name: "Concurrent Test Vault".to_string(),
                pid,
                teardown_failed: false,
                exited: false,
            })),
        );

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started1 = started.clone();
        let release1 = release.clone();
        let key1 = key.clone();
        let first = tokio::spawn(async move {
            stop_with_terminator(&key1, move |entry| {
                Box::pin(async move {
                    started1.notify_one();
                    release1.notified().await;
                    terminate(entry).await
                })
            })
            .await
        });

        // Wait until first stop is actively inside teardown.
        started.notified().await;

        let key2 = key.clone();
        let mut second = tokio::spawn(async move { stop(&key2).await });

        // Second stop must NOT return Ok while first stop is still waiting.
        let early = tokio::time::timeout(std::time::Duration::from_millis(50), &mut second).await;
        assert!(
            early.is_err(),
            "concurrent stop must wait while first teardown is still in flight"
        );

        release.notify_one();
        assert!(first.await.unwrap().is_ok());
        assert!(second.await.unwrap().is_ok());
        assert!(!VAULT_MOUNTS.lock().await.contains_key(&key));
    }

    /// CodeRabbit review 6213152952 (vault_mount.rs:397): drive `stop_all`
    /// through both 5s deadlines with an unresponsive child under a paused
    /// clock, verify it fails boundedly while keeping the entry tracked, and
    /// confirm a retry completes once the child exits.
    #[tokio::test(start_paused = true)]
    async fn stop_all_handles_unresponsive_child_boundedly_and_allows_retry() {
        let _vault_test = TEST_VAULT_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let mp = dir.path().join("vault-unresponsive-mp");
        std::fs::create_dir_all(&mp).unwrap();
        let key = "vault-stop-all-never-resolves".to_string();
        let kills = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        VAULT_MOUNTS.lock().await.insert(
            key.clone(),
            Arc::new(AsyncMutex::new(ActiveVaultMount {
                child: VaultChild::NeverResolves(Arc::clone(&kills)),
                mountpoint: mp.clone(),
                #[cfg(target_os = "linux")]
                kind: "aerovault".to_string(),
                #[cfg(target_os = "linux")]
                display_name: "Unresponsive Vault".to_string(),
                #[cfg(unix)]
                pid: 0,
                teardown_failed: false,
                exited: false,
            })),
        );

        let t0 = tokio::time::Instant::now();
        let errs = stop_all()
            .await
            .expect_err("unresponsive vault child must fail stop_all boundedly");
        let elapsed = t0.elapsed();
        assert!(
            errs.iter().any(|e| e.contains(&key)),
            "stop_all errors must name stuck vault: {errs:?}"
        );
        assert!(
            elapsed >= std::time::Duration::from_secs(10)
                && elapsed < std::time::Duration::from_secs(11),
            "stop_all must complete right after both 5s deadlines, got {elapsed:?}"
        );
        assert!(
            kills.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "start_kill must fire after graceful timeout"
        );
        assert!(
            VAULT_MOUNTS.lock().await.contains_key(&key),
            "failed vault must stay tracked for retry"
        );

        // Retry once child exits -> succeeds and removes entry.
        {
            let arc = VAULT_MOUNTS.lock().await.get(&key).cloned().unwrap();
            arc.lock().await.child = VaultChild::ExitsImmediately;
        }
        stop_all()
            .await
            .expect("retry stop_all succeeds once child exits");
        assert!(!VAULT_MOUNTS.lock().await.contains_key(&key));
    }

    /// CodeRabbit review 6213152952 (vault_mount.rs:373): once quit begins
    /// (`exiting == true`), publishing a vault mount is refused so an attach
    /// overlapping quit cannot survive `stop_all`.
    #[tokio::test]
    async fn publish_vault_mount_refuses_when_exiting_so_start_cannot_survive_quit() {
        let _vault_test = TEST_VAULT_LOCK.lock().await;
        let exiting = std::sync::atomic::AtomicBool::new(true);
        let dir = tempfile::tempdir().unwrap();
        let key = "vault-refused-during-quit".to_string();
        let entry = ActiveVaultMount {
            child: VaultChild::ExitsImmediately,
            mountpoint: dir.path().to_path_buf(),
            #[cfg(target_os = "linux")]
            kind: "aerovault".to_string(),
            #[cfg(target_os = "linux")]
            display_name: "Late Vault".to_string(),
            #[cfg(unix)]
            pid: 0,
            teardown_failed: false,
            exited: false,
        };
        let res = publish_vault_mount_with_exiting(key.clone(), entry, &exiting).await;
        assert!(
            res.is_err(),
            "vault mount publication must be refused once EXITING is set"
        );
        assert!(!VAULT_MOUNTS.lock().await.contains_key(&key));
    }

    /// 7AaEWt: if terminating an unpublished startup child fails to confirm
    /// exit within the deadlines, it must remain tracked in `VAULT_MOUNTS`
    /// with `teardown_failed = true` so Stop/Lock/Quit can retry cleanly once
    /// the child exits.
    #[tokio::test(start_paused = true)]
    async fn startup_failure_retains_unexited_child_for_retry_stop() {
        let _vault_test = TEST_VAULT_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let mp = dir.path().join("vault-startup-stuck-mp");
        std::fs::create_dir_all(&mp).unwrap();
        let key = "vault-startup-timeout-stuck".to_string();
        let kills = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let doomed = ActiveVaultMount {
            child: VaultChild::NeverResolves(Arc::clone(&kills)),
            mountpoint: mp.clone(),
            #[cfg(target_os = "linux")]
            kind: "aerovault".to_string(),
            #[cfg(target_os = "linux")]
            display_name: "Stuck Startup".to_string(),
            #[cfg(unix)]
            pid: 0,
            teardown_failed: false,
            exited: false,
        };

        let mut guard = InFlightStartGuard::reserve(key.clone()).await.unwrap();
        // 7Aa1Q5: an overlapping start for the same key is refused while the
        // first start holds the reservation, so it cannot displace the working
        // mount.
        assert!(
            InFlightStartGuard::reserve(key.clone()).await.is_err(),
            "overlapping vault start for the same key must be rejected"
        );
        terminate_or_retain_failed_startup(key.clone(), doomed, &mut guard).await;
        assert!(kills.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        let retained = VAULT_MOUNTS
            .lock()
            .await
            .get(&key)
            .cloned()
            .expect("unexited startup child must stay tracked in VAULT_MOUNTS");
        assert!(retained.lock().await.teardown_failed);

        // Once child exits, retry stop cleans it up and removes the entry.
        retained.lock().await.child = VaultChild::ExitsImmediately;
        stop(&key)
            .await
            .expect("retry stop cleans up retained startup child");
        assert!(!VAULT_MOUNTS.lock().await.contains_key(&key));
        assert!(!mp.exists());
    }

    /// 7AaE9B: `stop_all` must wait for any in-flight `start` to settle before
    /// returning so an unpublished child starting concurrently with quit can
    /// never survive process exit.
    #[tokio::test]
    async fn stop_all_waits_for_in_flight_start_before_completing() {
        let _vault_test = TEST_VAULT_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let mp = dir.path().join("vault-inflight-mp");
        std::fs::create_dir_all(&mp).unwrap();
        let key = "vault-inflight-start-race".to_string();

        let mut guard = InFlightStartGuard::reserve(key.clone()).await.unwrap();
        let mut stop_task = tokio::spawn(async move { stop_all().await });

        // While start is still in flight, stop_all must not complete yet.
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(40), &mut stop_task).await;
        assert!(
            early.is_err(),
            "stop_all must wait for in-flight vault start before returning"
        );

        // 7AavJ_ / 7Aa1Q-: insert the live child and release the in-flight guard
        // atomically under VAULT_MOUNTS; stop_all must rescan and tear it down.
        {
            let mut active = VAULT_MOUNTS.lock().await;
            active.insert(
                key.clone(),
                Arc::new(AsyncMutex::new(ActiveVaultMount {
                    child: VaultChild::ExitsImmediately,
                    mountpoint: mp.clone(),
                    #[cfg(target_os = "linux")]
                    kind: "aerovault".to_string(),
                    #[cfg(target_os = "linux")]
                    display_name: "InFlight".to_string(),
                    #[cfg(unix)]
                    pid: 0,
                    teardown_failed: false,
                    exited: false,
                })),
            );
            guard.release_under_vault_lock();
        }
        drop(guard);

        stop_task
            .await
            .unwrap()
            .expect("stop_all drains in-flight start and tears down its child");
        assert!(
            !VAULT_MOUNTS.lock().await.contains_key(&key),
            "no child from an overlapping start may survive stop_all"
        );
        assert!(!mp.exists());
    }
}
