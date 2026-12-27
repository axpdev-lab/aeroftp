// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet -- AI-assisted (see AI-TRANSPARENCY.md)

//! Persistent mount manager for AeroFTP.
//!
//! Bridges saved server profiles to the OS filesystem layer via the
//! `aeroftp-cli mount` subcommand (FUSE on Linux, WebDAV bridge on Windows).
//!
//! Two storage modes for the mount registry:
//! - **Sidecar** (default): `<config>/aeroftp/mounts.json`, plaintext, readable
//!   by external daemons (systemd-user, Task Scheduler) without needing to
//!   unlock the vault.
//! - **Vault**: encrypted under the master password via `CredentialStore`.
//!   Requires the vault to be unlocked at app start.
//!
//! Mount configs never contain secrets; credentials are resolved by the CLI
//! through the `--profile` flag against the same vault used by the GUI.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tokio::sync::Mutex as AsyncMutex;

use crate::credential_store::{CredentialError, CredentialStore};

const SIDECAR_FILENAME: &str = "mounts.json";
const VAULT_REGISTRY_KEY: &str = "aeroftp_mounts_registry";
const DEFAULT_CACHE_TTL: u64 = 30;

/// Persisted mount configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountConfig {
    pub id: String,
    pub name: String,
    /// Saved server profile name (lookup key in the credential store).
    pub profile: String,
    #[serde(default = "default_remote_path")]
    pub remote_path: String,
    /// Linux/macOS: empty directory path. Windows: drive letter like "Z:".
    pub mountpoint: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl: u64,
    #[serde(default)]
    pub allow_other: bool,
    /// Mount automatically on system boot (Phase B autostart).
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default)]
    pub created_at: String,
    /// The account whose saved server `profile` names, as
    /// [`crate::cloud_config::CloudConfig::account`]. `None` for a mount saved
    /// before accounts were recorded: every account may start it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

fn default_remote_path() -> String {
    "/".to_string()
}
fn default_cache_ttl() -> u64 {
    DEFAULT_CACHE_TTL
}

/// Storage backend for the mount registry.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StorageMode {
    #[default]
    Sidecar,
    Vault,
}

/// On-disk shape of the mount registry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MountRegistry {
    #[serde(default)]
    pub storage_mode: StorageMode,
    #[serde(default)]
    pub mounts: Vec<MountConfig>,
}

/// Runtime state of an active mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)] // Failed reserved for richer state transitions
pub enum MountState {
    Stopped,
    Starting,
    Running,
    Failed,
    Unmounting,
}

#[derive(Debug, Clone, Serialize)]
pub struct MountStatus {
    pub id: String,
    pub state: MountState,
    pub pid: Option<u32>,
    pub started_at: Option<String>,
    pub error: Option<String>,
}

enum MountChild {
    Process(Box<tokio::process::Child>),
    #[cfg(test)]
    NeverResolves(std::sync::Arc<std::sync::atomic::AtomicUsize>),
    #[cfg(test)]
    ExitsImmediately,
    #[cfg(test)]
    AlreadyExited,
}

impl MountChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            MountChild::Process(c) => c.try_wait(),
            #[cfg(test)]
            MountChild::NeverResolves(_) | MountChild::ExitsImmediately => Ok(None),
            #[cfg(test)]
            MountChild::AlreadyExited => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    Ok(Some(std::process::ExitStatus::from_raw(0)))
                }
                #[cfg(windows)]
                {
                    use std::os::windows::process::ExitStatusExt;
                    Ok(Some(std::process::ExitStatus::from_raw(0)))
                }
            }
        }
    }

    #[cfg(windows)]
    fn start_kill(&mut self) -> std::io::Result<()> {
        match self {
            MountChild::Process(c) => c.start_kill(),
            #[cfg(test)]
            MountChild::NeverResolves(kills) => {
                kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            #[cfg(test)]
            MountChild::ExitsImmediately | MountChild::AlreadyExited => Ok(()),
        }
    }
}

const SHARE_READER_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// Per-mount-ID deletion revision bumped whenever `stop_and_delete_config`
/// removes a saved configuration, before releasing the deletion reservation.
/// `start_mount` snapshots only this mount ID's revision before loading the registry so
/// deleting mount A never blocks an overlapping start of mount B (7AaEWg,
/// Greptile 7AavKH).
static CONFIG_DELETE_REV_BY_ID: LazyLock<std::sync::Mutex<HashMap<String, u64>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn delete_rev_for(id: &str) -> u64 {
    CONFIG_DELETE_REV_BY_ID
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .copied()
        .unwrap_or(0)
}

fn bump_delete_rev(id: &str) {
    let mut map = CONFIG_DELETE_REV_BY_ID
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let entry = map.entry(id.to_string()).or_insert(0);
    *entry = entry.saturating_add(1);
}

/// Legacy sanitized OS autostart slot key (used by older releases where
/// non-alphanumeric characters collapsed to `_`, e.g. `backup.one` and
/// `backup_one` sharing `backup_one`; 7Aa1Qo, 7AbgmR).
fn legacy_autostart_slot_key(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Collision-free OS autostart slot key for a mount ID. IDs made solely of
/// `[A-Za-z0-9_-]` keep their exact name; IDs containing any other character
/// (such as `.`) append an 8-hex FNV-1a hash of the exact ID so two distinct
/// mount IDs never overwrite each other's systemd unit or Windows task
/// (7AbgmR).
fn unique_autostart_slot_key(id: &str) -> String {
    let legacy = legacy_autostart_slot_key(id);
    if legacy == id {
        legacy
    } else {
        let mut h: u32 = 0x811c_9dc5;
        for b in id.as_bytes() {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        format!("{legacy}-h{h:08x}")
    }
}

/// Parse the mount ID owned by an installed systemd unit file: prefers the
/// explicit `# AeroFTP-Mount-ID: <id>` header, falling back to matching the
/// `ExecStart=` command line against candidate configs for legacy units
/// written before the header existed (7AbgmR).
#[cfg(any(target_os = "linux", test))]
fn autostart_unit_owner_id(unit_contents: &str, candidates: &[&MountConfig]) -> Option<String> {
    for line in unit_contents.lines() {
        if let Some(rest) = line.trim().strip_prefix("# AeroFTP-Mount-ID:") {
            let id = rest.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    let exec_line = unit_contents
        .lines()
        .find_map(|line| line.trim().strip_prefix("ExecStart="))?;
    for cfg in candidates {
        let needle = format!(
            "--profile {} mount {} _ {} --cache-ttl ",
            shell_escape_autostart(&cfg.profile),
            shell_escape_autostart(&cfg.mountpoint),
            shell_escape_autostart(&cfg.remote_path),
        );
        if exec_line.contains(&needle) {
            return Some(cfg.id.clone());
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn shell_escape_autostart(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | ':'))
    {
        s.to_string()
    } else {
        let escaped = s.replace('\'', "'\\''");
        format!("'{}'", escaped)
    }
}

/// What OS autostart cleanup must do when deleting `deleted_cfg` while
/// `surviving` mounts remain in the registry (7AbgmR).
#[derive(Debug, Clone, PartialEq, Eq)]
enum AutostartDeleteAction {
    None,
    Uninstall {
        remove_unique: bool,
        remove_legacy: bool,
    },
    ReplaceLegacyWith {
        remove_unique: bool,
        replacement: Box<MountConfig>,
    },
}

fn plan_autostart_cleanup_on_delete(
    deleted_cfg: &MountConfig,
    surviving: &[MountConfig],
    installed_legacy_unit: Option<&str>,
) -> AutostartDeleteAction {
    let deleted_unique = unique_autostart_slot_key(&deleted_cfg.id);
    let deleted_legacy = legacy_autostart_slot_key(&deleted_cfg.id);
    let has_distinct_unique = deleted_unique != deleted_legacy;
    let colliding_survivor = surviving
        .iter()
        .find(|m| m.auto_start && legacy_autostart_slot_key(&m.id) == deleted_legacy);

    // Inspect who actually owns an installed legacy colliding unit (if any).
    let legacy_owner: Option<String> = {
        #[cfg(any(target_os = "linux", test))]
        {
            if let Some(contents) = installed_legacy_unit {
                let mut candidates: Vec<&MountConfig> = Vec::with_capacity(surviving.len() + 1);
                candidates.push(deleted_cfg);
                candidates.extend(surviving.iter());
                autostart_unit_owner_id(contents, &candidates)
            } else {
                None
            }
        }
        #[cfg(not(any(target_os = "linux", test)))]
        {
            let _ = installed_legacy_unit;
            None
        }
    };

    // If a legacy unit is present on disk and explicitly owned by a surviving
    // mount, NEVER remove or overwrite that surviving mount's legacy unit.
    if let Some(owner_id) = legacy_owner.as_deref() {
        if owner_id != deleted_cfg.id && surviving.iter().any(|m| m.id == owner_id) {
            return if has_distinct_unique && deleted_cfg.auto_start {
                AutostartDeleteAction::Uninstall {
                    remove_unique: true,
                    remove_legacy: false,
                }
            } else {
                AutostartDeleteAction::None
            };
        }
        if owner_id == deleted_cfg.id {
            if let Some(survivor) = colliding_survivor {
                return AutostartDeleteAction::ReplaceLegacyWith {
                    remove_unique: has_distinct_unique,
                    replacement: Box::new(survivor.clone()),
                };
            }
            return AutostartDeleteAction::Uninstall {
                remove_unique: has_distinct_unique,
                remove_legacy: true,
            };
        }
    }

    // No inspected legacy unit owner matched: fall back to safe slot logic.
    if !deleted_cfg.auto_start {
        return AutostartDeleteAction::None;
    }
    if colliding_survivor.is_some() {
        if has_distinct_unique {
            AutostartDeleteAction::Uninstall {
                remove_unique: true,
                remove_legacy: false,
            }
        } else {
            AutostartDeleteAction::None
        }
    } else {
        AutostartDeleteAction::Uninstall {
            remove_unique: has_distinct_unique,
            remove_legacy: true,
        }
    }
}

#[derive(Clone)]
struct PendingUnmap {
    mountpoint: String,
    mapped_share: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    share_reader: std::sync::Arc<AsyncMutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl PendingUnmap {
    async fn drain_mapped_share(&self) -> Result<Option<String>, String> {
        let mut guard = self.share_reader.lock().await;
        drain_share_reader_slot(&self.mapped_share, &mut guard).await
    }
}

async fn drain_share_reader_slot(
    mapped_share: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
    reader_slot: &mut Option<tokio::task::JoinHandle<()>>,
) -> Result<Option<String>, String> {
    if let Some(reader) = reader_slot.as_mut() {
        match tokio::time::timeout(SHARE_READER_DRAIN_TIMEOUT, reader).await {
            Ok(_) => {
                *reader_slot = None;
            }
            Err(_) => {
                let current = mapped_share
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if current.is_some() {
                    return Ok(current);
                }
                return Err(
                    "Timed out waiting for Windows drive mapping status; retry unmount".to_string(),
                );
            }
        }
    }
    Ok(mapped_share
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone())
}

struct ActiveMount {
    child: MountChild,
    pid: u32,
    started_at: String,
    #[cfg_attr(not(windows), allow(dead_code))]
    mountpoint: String,
    /// Exact Windows WebDAV share URL (`http://127.0.0.1:<port>`) recorded when
    /// the child starts mapping the drive letter. `None` while the child has
    /// never mapped a drive, so cleanup never disconnects an unrelated user
    /// share (7AYfRX).
    mapped_share: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Background stderr reader task populating `mapped_share` on Windows.
    /// Awaited boundedly after child exit so buffered share notices are never
    /// missed due to scheduler races before drive cleanup runs (7AZ4uh,
    /// 7AaEWl).
    share_reader: Option<tokio::task::JoinHandle<()>>,
}

impl ActiveMount {
    async fn drain_mapped_share(&mut self) -> Result<Option<String>, String> {
        drain_share_reader_slot(&self.mapped_share, &mut self.share_reader).await
    }

    fn into_pending_unmap(self) -> PendingUnmap {
        PendingUnmap {
            mountpoint: self.mountpoint,
            mapped_share: self.mapped_share,
            share_reader: std::sync::Arc::new(AsyncMutex::new(self.share_reader)),
        }
    }
}

static ACTIVE: LazyLock<AsyncMutex<HashMap<String, ActiveMount>>> =
    LazyLock::new(|| AsyncMutex::new(HashMap::new()));

/// Ids with a stop in progress. A pending stop keeps ownership of its id:
/// `start_mount` refuses the id until the stop completes, and the timeout
/// reinsert must not replace an entry another start created (7AOzGE).
/// Runtime lock order: ACTIVE -> STOPPING -> STARTING -> PENDING_UNMAP
/// when those locks are nested.
static STOPPING: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Ids reserved by `stop_and_delete_config` from before stop through config
/// removal (7AYfRU). The reservation is a set entry. The mutex only protects
/// the reservation decision, in order DELETING -> STARTING. Release both
/// mutexes before acquiring ACTIVE or awaiting teardown.
static DELETING: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Ids currently between pre-spawn validation and `ACTIVE` publication in
/// `start_mount`. Coordinating `DeletingGuard` and `StartingMountGuard` through
/// this set prevents a stale start from spawning a child after delete commits
/// AND prevents delete from removing a config while its child is mid-spawn
/// (7Abf1N).
static STARTING: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Owns an id in DELETING. The mutex is released when acquire returns.
struct DeletingGuard(String);

impl DeletingGuard {
    fn acquire(id: &str) -> Result<Self, String> {
        #[cfg(test)]
        DELETING_LOCK_PROBE.with(|probe| {
            if let Some(probe) = probe.take() {
                probe
                    .send(matches!(
                        DELETING.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ))
                    .unwrap();
            }
        });
        let mut deleting = DELETING.lock().unwrap_or_else(|p| p.into_inner());
        if STARTING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(id)
        {
            return Err(format!(
                "Mount '{}' is currently starting; retry delete once it settles",
                id
            ));
        }
        if !deleting.insert(id.to_string()) {
            return Err(format!("Mount '{}' is already being deleted", id));
        }
        Ok(Self(id.to_string()))
    }
}

impl Drop for DeletingGuard {
    fn drop(&mut self) {
        DELETING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

#[cfg(test)]
thread_local! {
    static DELETING_LOCK_PROBE: std::cell::Cell<Option<std::sync::mpsc::Sender<bool>>> =
        const { std::cell::Cell::new(None) };
    static BEFORE_STARTING_INSERT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

struct StartingMountGuard {
    id: String,
}

impl StartingMountGuard {
    async fn reserve(
        id: &str,
        name: &str,
        exiting: &std::sync::atomic::AtomicBool,
        expected_config_rev: Option<u64>,
    ) -> Result<Self, String> {
        if exiting.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Application is quitting".to_string());
        }
        let reservation = {
            // Reserve STARTING under DELETING so a delete cannot claim the id
            // between the check and the insertion. Keep only the reservation
            // across the subsequent ACTIVE wait.
            let deleting = DELETING.lock().unwrap_or_else(|p| p.into_inner());
            if deleting.contains(id) {
                return Err(format!("Mount '{}' is being deleted", name));
            }
            if expected_config_rev.is_some_and(|rev| delete_rev_for(id) != rev) {
                return Err(format!(
                    "Mount '{}' configuration changed while starting; retry start",
                    name
                ));
            }
            #[cfg(test)]
            BEFORE_STARTING_INSERT.with(|hook| {
                if let Some(hook) = hook.take() {
                    hook();
                }
            });
            let mut starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
            if !starting.insert(id.to_string()) {
                return Err(format!("Mount '{}' is already starting", name));
            }
            Self { id: id.to_string() }
        };

        // Recheck EXITING under ACTIVE after making the reservation visible
        // to stop_all. A failed runtime check drops the reservation before spawn.
        let active = ACTIVE.lock().await;
        check_mount_start_runtime(id, name, exiting, &active)?;
        Ok(reservation)
    }
}

impl Drop for StartingMountGuard {
    fn drop(&mut self) {
        STARTING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
    }
}

/// Check the runtime state while holding ACTIVE. STOPPING and PENDING_UNMAP
/// also guard the handoff from a stopped child to pending drive cleanup.
fn check_mount_start_runtime(
    id: &str,
    name: &str,
    exiting: &std::sync::atomic::AtomicBool,
    active: &HashMap<String, ActiveMount>,
) -> Result<(), String> {
    if exiting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("Application is quitting".to_string());
    }
    if active.contains_key(id) {
        return Err(format!("Mount '{}' is already running", name));
    }
    if STOPPING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(id)
    {
        return Err(format!(
            "Mount '{}' is stopping; retry once it finishes",
            name
        ));
    }
    if PENDING_UNMAP
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(id)
    {
        return Err(format!(
            "Mount '{}' still has pending drive cleanup; retry unmount first",
            name
        ));
    }
    Ok(())
}

/// Exited mounts whose Windows drive cleanup is still pending. Retain the
/// reported share so a retry can inspect the mapping. If it still points to
/// that share, the user must verify and disconnect it manually (7AaEWi).
static PENDING_UNMAP: LazyLock<std::sync::Mutex<HashMap<String, PendingUnmap>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
#[derive(Debug, Clone)]
struct TestUnmapBehavior {
    /// Current target reported for the drive letter (`None` = unmapped).
    current_target: Option<String>,
    query_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
static TEST_UNMAP_FAIL: LazyLock<std::sync::Mutex<HashMap<String, bool>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
struct TestDeleteAfterStopPause {
    entered: std::sync::Arc<tokio::sync::Notify>,
    resume: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(test)]
static TEST_DELETE_AFTER_STOP_PAUSE: LazyLock<
    std::sync::Mutex<HashMap<String, TestDeleteAfterStopPause>>,
> = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
static TEST_UNMAP_BEHAVIOR: LazyLock<std::sync::Mutex<HashMap<String, TestUnmapBehavior>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Test hook: the next `stop_mount_outcome(id)` for a matching mount id returns
/// this forced outcome, scoped by id so parallel tests never steal each other's
/// injection.
#[cfg(test)]
static TEST_STOP_OUTCOME: LazyLock<std::sync::Mutex<HashMap<String, StopOutcome>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Test hook: pause a real `stop_mount_outcome` right after it removes the
/// entry from `ACTIVE` and claims `STOPPING`, scoped by mount id so concurrent
/// `stop_and_delete_config` calls can be tested against a live pending stop
/// without interfering with parallel tests (7AUFnU).
#[cfg(test)]
struct TestStopPause {
    entered: std::sync::Arc<tokio::sync::Notify>,
    resume: std::sync::Arc<tokio::sync::Notify>,
    force_teardown_failure: bool,
}

#[cfg(test)]
static TEST_STOP_PAUSE: LazyLock<std::sync::Mutex<HashMap<String, TestStopPause>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Serializes the load-mutate-save of the mount registry: the Tauri mount
/// commands reach the `*_at` mutators concurrently and, without this, two
/// upserts can each load the same registry and lose one update.
static MOUNT_REGISTRY_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Sidecar config path.
fn sidecar_path() -> PathBuf {
    crate::portable::aeroftp_data_root()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
        .join(SIDECAR_FILENAME)
}

/// Locate the bundled `aeroftp-cli` binary.
///
/// Search order:
/// 1. Same directory as the running GUI executable (works for installed builds
///    and `cargo run`).
/// 2. `aeroftp-cli` on `PATH`.
pub(crate) fn locate_cli() -> Result<PathBuf, String> {
    let exe_name = if cfg!(windows) {
        "aeroftp-cli.exe"
    } else {
        "aeroftp-cli"
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    if let Ok(path_var) = std::env::var("PATH") {
        let separator = if cfg!(windows) { ';' } else { ':' };
        for dir in path_var.split(separator) {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join(exe_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(format!("Cannot locate {} binary on disk or PATH", exe_name))
}

fn detect_storage_mode_at(sidecar: &Path) -> StorageMode {
    if let Ok(content) = std::fs::read_to_string(sidecar) {
        if let Ok(reg) = serde_json::from_str::<MountRegistry>(&content) {
            return reg.storage_mode;
        }
    }
    StorageMode::Sidecar
}

/// Load the mount registry, transparently handling both storage modes.
///
/// Readers take the write lock too: a vault-mode save publishes the new
/// registry before the sidecar stub and rolls it back if the stub write
/// fails, so an unlocked read in that window (`start_mount`, the list, the
/// autostart install) could act on a value that never stays saved. The
/// mutators never call this, they use [`load_registry_strict_at`] under the
/// lock, so the non-reentrant mutex cannot deadlock here.
pub fn load_registry() -> MountRegistry {
    let store = CredentialStore::from_cache();
    load_registry_at(&sidecar_path(), store.as_ref())
}

/// [`load_registry`] on an explicit sidecar path and store, so tests can
/// pin the read lock on the production reader.
fn load_registry_at(sidecar: &Path, store: Option<&CredentialStore>) -> MountRegistry {
    let _guard = MOUNT_REGISTRY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match detect_storage_mode_at(sidecar) {
        StorageMode::Sidecar => load_from_sidecar_at(sidecar),
        StorageMode::Vault => load_from_vault_with(store).unwrap_or_else(|e| {
            tracing::warn!(
                "Mount registry vault load failed ({}), falling back to sidecar",
                e
            );
            load_from_sidecar_at(sidecar)
        }),
    }
}

fn load_from_sidecar_at(path: &Path) -> MountRegistry {
    if !path.exists() {
        return MountRegistry::default();
    }
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_else(|e| {
            tracing::warn!(
                "Mount registry parse failed: {}",
                crate::util::describe_json_error(&e)
            );
            MountRegistry::default()
        }),
        Err(e) => {
            tracing::warn!("Mount registry read failed: {}", e);
            MountRegistry::default()
        }
    }
}

/// Strict sidecar load for the write path: a `mounts.json` that exists but
/// cannot be read or parsed is an error, never an empty registry a mutator
/// would save over the mounts it could not read. `exists()` is deliberately
/// not used: it reports false on metadata errors too, which would pick the
/// default and lose the file.
fn load_from_sidecar_strict_at(path: &Path) -> Result<MountRegistry, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MountRegistry::default());
        }
        Err(e) => {
            return Err(format!(
                "Mount registry read failed '{}': {}",
                path.display(),
                e
            ));
        }
    };
    serde_json::from_str(&content).map_err(|e| {
        format!(
            "Mount registry parse failed '{}': {}",
            path.display(),
            crate::util::describe_json_error(&e)
        )
    })
}

/// [`load_registry`] for the mutating paths (`upsert_config`,
/// `delete_config`, `switch_storage_mode`): same storage-mode resolution,
/// strict reads, and no cross-store fallback: in Vault mode the sidecar is
/// only a stub, so falling back to it would hand the mutator an empty
/// registry it would save over the real one.
///
/// The sidecar path and the vault store are explicit so tests can run the
/// mutators against a tempdir and a real test vault; the public entry points
/// pass `sidecar_path()` and `CredentialStore::from_cache()`.
fn load_registry_strict_at(
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<MountRegistry, String> {
    // One sidecar read decides everything: its `storage_mode` names the
    // authoritative store. Reading it twice would leave a window in which a
    // concurrent migration flips the answer between the two reads.
    let sidecar_registry = load_from_sidecar_strict_at(sidecar)?;
    match sidecar_registry.storage_mode {
        StorageMode::Vault => registry_from_vault_store(store.ok_or("Vault is locked")?),
        StorageMode::Sidecar => Ok(sidecar_registry),
    }
}

/// Strict vault load: only a genuinely absent key means an empty registry.
/// Every other `CredentialError` (unreadable vault.db, failed decrypt,
/// serialization) propagates, so a mutator never saves over a registry it
/// could not read.
fn registry_from_vault_store(store: &CredentialStore) -> Result<MountRegistry, String> {
    vault_registry_from_get(store.get(VAULT_REGISTRY_KEY))
}

/// The registry stored in the vault. The vault is read only when the sidecar
/// says Vault mode, so that is its mode whatever the payload claims: a payload
/// without the field (which defaults to Sidecar) or naming Sidecar would send
/// the next save into the plaintext sidecar and make a switch to Sidecar a
/// no-op that migrates nothing.
fn parse_vault_registry(json: &str) -> Result<MountRegistry, String> {
    let registry: MountRegistry = serde_json::from_str(json).map_err(|e| {
        format!(
            "Mount registry vault parse: {}",
            crate::util::describe_json_error(&e)
        )
    })?;
    Ok(MountRegistry {
        storage_mode: StorageMode::Vault,
        ..registry
    })
}

/// [`registry_from_vault_store`] core on the raw `store.get` result, pure so
/// the NotFound-vs-error rule is testable without a vault.
fn vault_registry_from_get(get: Result<String, CredentialError>) -> Result<MountRegistry, String> {
    match get {
        Ok(json) => parse_vault_registry(&json),
        Err(CredentialError::NotFound(_)) => Ok(MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: Vec::new(),
        }),
        Err(e) => Err(format!("Mount registry vault read: {}", e)),
    }
}

fn load_from_vault_with(store: Option<&CredentialStore>) -> Result<MountRegistry, String> {
    let store = store.ok_or("Vault is locked")?;
    match store.get(VAULT_REGISTRY_KEY) {
        Ok(json) => parse_vault_registry(&json),
        Err(_) => Ok(MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: Vec::new(),
        }),
    }
}

/// Persist registry, atomic write, to the store its `storage_mode` names.
fn save_registry_at(
    registry: &MountRegistry,
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<(), String> {
    match registry.storage_mode {
        StorageMode::Sidecar => save_to_sidecar_at(registry, sidecar),
        StorageMode::Vault => {
            save_to_vault_with(store.ok_or("Vault is locked")?, registry, sidecar)
        }
    }
}

fn save_to_sidecar_at(registry: &MountRegistry, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create config directory: {}", e))?;
    }
    let json = serde_json::to_string_pretty(registry)
        .map_err(|e| format!("Mount registry serialize: {}", e))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("Mount registry write: {}", e))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("Mount registry rename: {}", e))?;
    Ok(())
}

/// A test's pause point inside [`save_to_vault_with`], after the vault store
/// and before the stub write: the window a failed stub write rolls back.
/// Keyed by the sidecar path, so a save of another test never runs it.
#[cfg(test)]
type StubWritePause = (std::path::PathBuf, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static BEFORE_STUB_WRITE: std::sync::Mutex<Option<StubWritePause>> = std::sync::Mutex::new(None);

/// Vault-mode save on an explicit store and sidecar path, so tests can pin
/// the stub-write rule against a real test vault.
fn save_to_vault_with(
    store: &CredentialStore,
    registry: &MountRegistry,
    sidecar: &Path,
) -> Result<(), String> {
    let json =
        serde_json::to_string(registry).map_err(|e| format!("Mount registry serialize: {}", e))?;
    // Snapshot the previous value first: if the sidecar stub write fails
    // after the vault store, the vault entry must be rolled back, or the
    // caller sees an error while the mutation is already committed (a
    // retried upsert would then duplicate the mount).
    let previous = match store.get(VAULT_REGISTRY_KEY) {
        Ok(value) => Some(value),
        Err(CredentialError::NotFound(_)) => None,
        Err(e) => return Err(format!("Mount registry vault read: {}", e)),
    };
    store
        .store(VAULT_REGISTRY_KEY, &json)
        .map_err(|e| format!("Mount registry vault store: {}", e))?;
    #[cfg(test)]
    {
        let mut slot = BEFORE_STUB_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|(path, _)| path == sidecar) {
            let (_, pause) = slot.take().unwrap();
            drop(slot);
            pause();
        }
    }
    // Keep a sidecar stub recording the storage mode so external readers know
    // where to look (but no mount data leaks). A failed stub write must
    // surface: silently losing it would flip the detected mode back to
    // Sidecar and orphan the vault registry.
    let stub = MountRegistry {
        storage_mode: StorageMode::Vault,
        mounts: Vec::new(),
    };
    if let Err(stub_err) = save_to_sidecar_at(&stub, sidecar) {
        let rollback = match &previous {
            Some(value) => store
                .store(VAULT_REGISTRY_KEY, value)
                .map_err(|e| format!("Mount registry vault restore: {}", e)),
            None => store
                .delete(VAULT_REGISTRY_KEY)
                .map_err(|e| format!("Mount registry vault restore: {}", e)),
        };
        return Err(match rollback {
            Ok(()) => stub_err,
            Err(restore_err) => format!("{}; {}", stub_err, restore_err),
        });
    }
    Ok(())
}

/// Switch storage mode, migrating the existing list.
pub fn switch_storage_mode(target: StorageMode) -> Result<(), String> {
    let store = CredentialStore::from_cache();
    switch_storage_mode_at(target, &sidecar_path(), store.as_ref())
}

fn switch_storage_mode_at(
    target: StorageMode,
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<(), String> {
    let _guard = MOUNT_REGISTRY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut current = load_registry_strict_at(sidecar, store)?;
    if current.storage_mode == target {
        return Ok(());
    }
    if target == StorageMode::Vault && store.is_none() {
        return Err("Vault must be unlocked before switching to vault storage mode".to_string());
    }
    current.storage_mode = target;
    save_registry_at(&current, sidecar, store)?;
    if target == StorageMode::Sidecar {
        // Best-effort: clear the vault entry so we don't leave stale duplicates.
        if let Some(store) = store {
            let _ = store.delete(VAULT_REGISTRY_KEY);
        }
    }
    Ok(())
}

/// Reject shell-metacharacter and newline injection vectors in fields that
/// later land in a command line (the login task of Windows)
/// or in line-oriented config files (Linux systemd `ExecStart=` is a single
/// line, a stray `\n` breaks unit parsing). The Windows autostart path used
/// to interpolate these strings via three no-op `.replace('"', "\"")` calls
/// (Z.4.3.f2): rejecting at config-time closes the entire class. The
/// allowed set is permissive on purpose, real-world profile names and
/// remote paths can legitimately contain spaces, dots, slashes, dashes,
/// underscores, and unicode letters/digits; only the metacharacter set
/// known to break a `CommandLineToArgvW` quoting context is refused.
fn validate_no_shell_specials(field: &str, value: &str) -> Result<(), String> {
    for (idx, ch) in value.chars().enumerate() {
        if matches!(ch, '"' | ';' | '&' | '|' | '\n' | '\r' | '\0' | '`' | '$') {
            return Err(format!(
                "{} cannot contain shell-metacharacters (found {:?} at byte offset {})",
                field, ch, idx
            ));
        }
    }
    Ok(())
}

/// Validate that a mountpoint string is well-formed for the current platform.
fn validate_mountpoint(mp: &str) -> Result<(), String> {
    if mp.trim().is_empty() {
        return Err("Mountpoint cannot be empty".to_string());
    }
    #[cfg(windows)]
    {
        let letter = mp.trim().trim_end_matches(':');
        if letter.len() != 1
            || !letter
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            return Err("Windows mountpoint must be a drive letter like 'Z:'".to_string());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let path = std::path::Path::new(mp);
        if !path.is_absolute() {
            return Err("Mount path must be absolute".to_string());
        }
        Ok(())
    }
}

/// Save (insert or update) a mount config. A new mount, or one whose server
/// was chosen by this edit, is of the active account: `server_chosen` says it
/// when the name is the same, which servers of two accounts can share.
pub fn upsert_config(config: MountConfig, server_chosen: bool) -> Result<MountConfig, String> {
    upsert_config_revoking(config, server_chosen, uninstall_autostart)
}

/// [`upsert_config`], with what removes the login entry of a mount that is
/// given to another account: it names the account and the server of before. It
/// goes before the save, so that a removal that fails saves nothing and the
/// same save can be tried again.
pub(crate) fn upsert_config_revoking(
    mut config: MountConfig,
    server_chosen: bool,
    revoke: impl FnOnce(&str) -> Result<(), String>,
) -> Result<MountConfig, String> {
    config.account = crate::cloud_account::active_account()?;
    complete_and_validate(&mut config)?;
    if load_registry().mounts.iter().any(|before| {
        before.id == config.id
            && before.auto_start
            && !keeps_its_account(before, &config, server_chosen)
            && before.account != config.account
    }) {
        revoke(&config.id)?;
    }
    let store = CredentialStore::from_cache();
    upsert_config_at(config, server_chosen, &sidecar_path(), store.as_ref())
}

/// Renamed or given other options, a mount still names the same server, of the
/// account that saved it.
fn keeps_its_account(before: &MountConfig, config: &MountConfig, server_chosen: bool) -> bool {
    !server_chosen && before.profile == config.profile
}

fn upsert_config_at(
    mut config: MountConfig,
    server_chosen: bool,
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<MountConfig, String> {
    complete_and_validate(&mut config)?;

    let _guard = MOUNT_REGISTRY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut registry = load_registry_strict_at(sidecar, store)?;
    if let Some(slot) = registry.mounts.iter_mut().find(|m| m.id == config.id) {
        if keeps_its_account(slot, &config, server_chosen) {
            config.account = slot.account.clone();
        }
        *slot = config.clone();
    } else {
        registry.mounts.push(config.clone());
    }
    save_registry_at(&registry, sidecar, store)?;
    Ok(config)
}

/// Fill what a draft leaves empty, and refuse what cannot be saved.
fn complete_and_validate(config: &mut MountConfig) -> Result<(), String> {
    if config.id.trim().is_empty() {
        config.id = uuid::Uuid::new_v4().to_string();
    }
    if config.name.trim().is_empty() {
        config.name = config.profile.clone();
    }
    if config.profile.trim().is_empty() {
        return Err("Mount config requires a profile name".to_string());
    }
    if config.remote_path.is_empty() {
        config.remote_path = "/".to_string();
    }
    if config.cache_ttl == 0 {
        config.cache_ttl = DEFAULT_CACHE_TTL;
    }
    validate_no_shell_specials("Profile name", &config.profile)?;
    validate_no_shell_specials("Mount name", &config.name)?;
    validate_no_shell_specials("Remote path", &config.remote_path)?;
    validate_mountpoint(&config.mountpoint)?;

    if config.created_at.is_empty() {
        config.created_at = Utc::now().to_rfc3339();
    }
    Ok(())
}

/// Outcome of a stop attempt, classified structurally: never by searching the
/// error text, because a timeout error quotes the mount id and an id may
/// itself contain "is not running".
#[derive(Debug, Clone, PartialEq, Eq)]
enum StopOutcome {
    Stopped,
    NotRunning,
    /// Another stop owns the id (it sits in `STOPPING` while its entry is out
    /// of `ACTIVE`): the mount is still being torn down, not gone.
    AlreadyStopping,
    Failed(String),
}

/// Stop the mount, then delete its saved configuration. A not-running stop
/// result still allows deletion; any other error (including a pending stop
/// owned by another caller) is a failed teardown of a still-running child,
/// and the configuration is kept so the mount stays listed and retryable
/// (7AOzGG).
///
/// The credential store is NOT captured before awaiting teardown: acquiring it
/// only after the child exits and checking the vault cache generation ensures
/// that a Lock Now or relock during teardown invalidates the pending delete
/// instead of writing with a stale cached key (7AWzYH).
pub async fn stop_and_delete_config(id: &str) -> Result<(), String> {
    // Before the teardown, which would stop the other account's mount; again
    // under the write lock, before the registry is saved.
    if let Some(cfg) = load_registry().mounts.iter().find(|m| m.id == id) {
        crate::cloud_account::refuse_delete_of_another_account(cfg.account.as_deref())?;
    }
    let initial_gen = CredentialStore::cache_generation();
    let autostart_action = stop_and_delete_config_with(
        id,
        &sidecar_path(),
        Some(initial_gen),
        || {
            (
                CredentialStore::from_cache(),
                CredentialStore::cache_generation(),
            )
        },
        true,
    )
    .await?;
    // Best-effort OS autostart cleanup based on actual installed unit identity
    // (7Aa1Qo, 7AbgmR, review 6213152952 MountManagerDialog:345).
    apply_autostart_delete_action(id, autostart_action);
    Ok(())
}

#[cfg(test)]
async fn stop_and_delete_config_at(
    id: &str,
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<(), String> {
    let _deleting = DeletingGuard::acquire(id)?;
    match stop_mount_outcome(id).await {
        StopOutcome::Stopped | StopOutcome::NotRunning => {}
        StopOutcome::AlreadyStopping => {
            return Err(format!("Mount '{}' is already stopping", id));
        }
        StopOutcome::Failed(e) => return Err(e),
    }
    delete_config_at(id, sidecar, store)
}

async fn stop_and_delete_config_with<F>(
    id: &str,
    sidecar: &Path,
    expected_gen: Option<u64>,
    resolve_store: F,
    use_cached_generation_write: bool,
) -> Result<AutostartDeleteAction, String>
where
    F: FnOnce() -> (Option<CredentialStore>, u64),
{
    let _deleting = DeletingGuard::acquire(id)?;
    // Keep the reservation through teardown and config removal. The
    // reservation outlives the mutex guard from DeletingGuard::acquire.
    let outcome = stop_mount_outcome(id).await;
    match outcome {
        StopOutcome::Stopped | StopOutcome::NotRunning => {}
        StopOutcome::AlreadyStopping => {
            return Err(format!("Mount '{}' is already stopping", id));
        }
        StopOutcome::Failed(e) => return Err(e),
    }
    #[cfg(test)]
    {
        let pause = TEST_DELETE_AFTER_STOP_PAUSE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.resume.notified().await;
        }
    }
    let _guard = MOUNT_REGISTRY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (store, current_gen) = resolve_store();
    let sidecar_registry = load_from_sidecar_strict_at(sidecar)?;
    let sidecar_already_vault_stub =
        sidecar_registry.storage_mode == StorageMode::Vault && sidecar_registry.mounts.is_empty();
    let mut registry = match sidecar_registry.storage_mode {
        StorageMode::Vault => {
            let store_ref = store
                .as_ref()
                .ok_or_else(|| "Vault is locked".to_string())?;
            if expected_gen.is_some_and(|g| g != current_gen) {
                return Err(
                    "Vault lock state changed during mount teardown; retry delete".to_string(),
                );
            }
            registry_from_vault_store(store_ref)?
        }
        StorageMode::Sidecar => sidecar_registry,
    };
    let deleted_cfg = registry
        .mounts
        .iter()
        .find(|m| m.id == id)
        .cloned()
        .ok_or_else(|| format!("Mount config '{}' not found", id))?;
    crate::cloud_account::refuse_delete_of_another_account(deleted_cfg.account.as_deref())?;
    registry.mounts.retain(|m| m.id != id);
    let installed_legacy = read_installed_legacy_autostart_unit(id);
    let autostart_action = plan_autostart_cleanup_on_delete(
        &deleted_cfg,
        &registry.mounts,
        installed_legacy.as_deref(),
    );
    let save_res = if registry.storage_mode == StorageMode::Vault && use_cached_generation_write {
        let gen = expected_gen.unwrap_or(current_gen);
        save_to_vault_for_generation(gen, &registry, sidecar, !sidecar_already_vault_stub)
    } else {
        save_registry_at(&registry, sidecar, store.as_ref())
    };
    if save_res.is_ok() {
        // Invalidate only this mount ID's in-flight starts before releasing
        // its deletion reservation (7AaEWg, Greptile 7AavKH).
        bump_delete_rev(id);
    }
    save_res.map(|()| autostart_action)
}

fn save_to_vault_for_generation(
    expected_gen: u64,
    registry: &MountRegistry,
    sidecar: &Path,
    rewrite_stub: bool,
) -> Result<(), String> {
    let json =
        serde_json::to_string(registry).map_err(|e| format!("Mount registry serialize: {}", e))?;
    let previous =
        CredentialStore::store_cached_for_generation(expected_gen, VAULT_REGISTRY_KEY, &json)
            .map_err(|e| format!("Mount registry vault store: {}", e))?;
    if rewrite_stub {
        let stub = MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: Vec::new(),
        };
        if let Err(stub_err) = save_to_sidecar_at(&stub, sidecar) {
            if let Some(prev) = previous {
                let _ = CredentialStore::store_cached_for_generation(
                    expected_gen,
                    VAULT_REGISTRY_KEY,
                    &prev,
                );
            }
            return Err(stub_err);
        }
    }
    Ok(())
}

#[cfg(test)]
fn delete_config_at(
    id: &str,
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<(), String> {
    let _guard = MOUNT_REGISTRY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut registry = load_registry_strict_at(sidecar, store)?;
    let before = registry.mounts.len();
    registry.mounts.retain(|m| m.id != id);
    if registry.mounts.len() == before {
        return Err(format!("Mount config '{}' not found", id));
    }
    save_registry_at(&registry, sidecar, store)
}

/// Suggest a default mountpoint for a profile name.
pub fn suggest_mountpoint(profile: &str) -> String {
    #[cfg(windows)]
    {
        let _ = profile;
        pick_free_drive_letter().unwrap_or_else(|_| "Z:".to_string())
    }
    #[cfg(not(windows))]
    {
        let safe: String = profile
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        home.join("aeroftp-mounts")
            .join(if safe.is_empty() { "mount" } else { &safe })
            .to_string_lossy()
            .into_owned()
    }
}

/// Find a free drive letter on Windows by checking which letters lack a `\` root.
#[cfg(windows)]
pub fn pick_free_drive_letter() -> Result<String, String> {
    use std::path::Path;
    for c in ('D'..='Z').rev() {
        let drive = format!("{}:\\", c);
        if !Path::new(&drive).exists() {
            return Ok(format!("{}:", c));
        }
    }
    Err("No free drive letter available".to_string())
}

#[cfg(not(windows))]
pub fn pick_free_drive_letter() -> Result<String, String> {
    Err("pick_free_drive_letter is only meaningful on Windows".to_string())
}

/// The saved mount `id`, refused when it belongs to another account.
pub(crate) fn config_to_start(id: &str) -> Result<MountConfig, String> {
    let cfg = load_registry()
        .mounts
        .into_iter()
        .find(|m| m.id == id)
        .ok_or_else(|| format!("Mount config '{}' not found", id))?;
    crate::cloud_account::refuse_mount_of_another_account(cfg.account.as_deref(), None)?;
    Ok(cfg)
}

/// Spawn a mount via the bundled `aeroftp-cli mount` subcommand.
pub async fn start_mount(id: &str) -> Result<MountStatus, String> {
    if crate::EXITING.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("Application is quitting".to_string());
    }
    let config_rev = delete_rev_for(id);
    let cfg = config_to_start(id)?;

    // Reserve startup BEFORE spawning so a stale start (after delete committed)
    // is rejected before the child can map a Windows drive letter, and any
    // concurrent delete waits/refuses until startup settles (7Abf1N).
    let start_guard =
        StartingMountGuard::reserve(id, &cfg.name, &crate::EXITING, Some(config_rev)).await?;

    // On Linux, ensure the mountpoint exists and is empty.
    #[cfg(target_os = "linux")]
    {
        let path = std::path::Path::new(&cfg.mountpoint);
        if !path.exists() {
            std::fs::create_dir_all(path)
                .map_err(|e| format!("Cannot create mountpoint {}: {}", cfg.mountpoint, e))?;
        } else if !path.is_dir() {
            return Err(format!("Mountpoint is not a directory: {}", cfg.mountpoint));
        }
    }

    let cli_path = locate_cli()?;
    let mut cmd = build_mount_command(&cli_path, &cfg);

    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn aeroftp-cli mount: {}", e))?;

    let pid = child.id().unwrap_or(0);
    let started_at = Utc::now().to_rfc3339();
    let mapped_share = std::sync::Arc::new(std::sync::Mutex::new(None));
    #[cfg(windows)]
    let share_reader = child.stderr.take().map(|stderr| {
        let share_slot = std::sync::Arc::clone(&mapped_share);
        tokio::spawn(async move {
            read_mapped_share(stderr, &share_slot).await;
        })
    });
    #[cfg(not(windows))]
    let share_reader = None;

    publish_active_mount_with_exiting_and_rev(
        start_guard,
        &cfg.name,
        ActiveMount {
            child: MountChild::Process(Box::new(child)),
            pid,
            started_at: started_at.clone(),
            mountpoint: cfg.mountpoint.clone(),
            mapped_share,
            share_reader,
        },
        &crate::EXITING,
        Some(config_rev),
    )
    .await?;

    Ok(MountStatus {
        id: id.to_string(),
        state: MountState::Starting,
        pid: Some(pid),
        started_at: Some(started_at),
        error: None,
    })
}

/// Build the `aeroftp-cli mount` command for a mount config. Always passes
/// `WINDOWS_MAPPED_SHARE_ENV=1` so Windows WebDAV drive mapping reports its
/// loopback share over the piped stderr channel even when CLI defaults enable
/// `quiet = true` or `json = true` (Greptile #1685 7AZ4uh).
fn build_mount_command(cli_path: &Path, cfg: &MountConfig) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(cli_path);
    cmd.arg("--profile")
        .arg(&cfg.profile)
        .arg("mount")
        .arg(&cfg.mountpoint)
        .arg("_")
        .arg(&cfg.remote_path)
        .arg("--cache-ttl")
        .arg(cfg.cache_ttl.to_string());
    if cfg.read_only {
        cmd.arg("--read-only");
    }
    if let Some(account) = &cfg.account {
        cmd.arg("--account").arg(account);
    }
    #[cfg(not(windows))]
    if cfg.allow_other {
        cmd.arg("--allow-other");
    }
    cmd.env(WINDOWS_MAPPED_SHARE_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    cmd
}

#[cfg(test)]
async fn publish_active_mount(id: &str, name: &str, mount: ActiveMount) -> Result<(), String> {
    let reservation = StartingMountGuard::reserve(id, name, &crate::EXITING, None).await?;
    publish_active_mount_with_exiting_and_rev(reservation, name, mount, &crate::EXITING, None).await
}

/// Transfer the start reservation to ACTIVE while holding the runtime lock.
/// The reservation excludes Delete until publication completes. Recheck
/// runtime state and revision before publishing. On error, the child is
/// dropped with kill_on_drop and the reservation is released.
async fn publish_active_mount_with_exiting_and_rev(
    reservation: StartingMountGuard,
    name: &str,
    mount: ActiveMount,
    exiting: &std::sync::atomic::AtomicBool,
    expected_config_rev: Option<u64>,
) -> Result<(), String> {
    let mut active = ACTIVE.lock().await;
    check_mount_start_runtime(&reservation.id, name, exiting, &active)?;
    if expected_config_rev.is_some_and(|rev| delete_rev_for(&reservation.id) != rev) {
        return Err(format!(
            "Mount '{}' configuration changed while starting; retry start",
            name
        ));
    }
    active.insert(reservation.id.clone(), mount);
    drop(reservation);
    Ok(())
}

const STOP_GRACEFUL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const STOP_KILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

trait StoppableChild {
    fn wait_exit(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<std::process::ExitStatus>>;
    fn force_kill(&mut self);
}

impl StoppableChild for MountChild {
    async fn wait_exit(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            MountChild::Process(c) => c.wait().await,
            #[cfg(test)]
            MountChild::NeverResolves(_) => std::future::pending().await,
            #[cfg(test)]
            MountChild::ExitsImmediately | MountChild::AlreadyExited => {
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
    fn force_kill(&mut self) {
        match self {
            MountChild::Process(c) => {
                let _ = c.start_kill();
            }
            #[cfg(test)]
            MountChild::NeverResolves(kills) => {
                kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            #[cfg(test)]
            MountChild::ExitsImmediately | MountChild::AlreadyExited => {}
        }
    }
}

/// Wait up to `graceful` for the child to exit; on timeout invoke `force_kill`
/// and wait up to `after_kill`. Returns `true` only when the child exited
/// within those bounds (7AWzYU).
async fn wait_for_child_exit_bounded<C: StoppableChild>(
    child: &mut C,
    graceful: std::time::Duration,
    after_kill: std::time::Duration,
) -> bool {
    if matches!(
        tokio::time::timeout(graceful, child.wait_exit()).await,
        Ok(Ok(_))
    ) {
        return true;
    }
    child.force_kill();
    matches!(
        tokio::time::timeout(after_kill, child.wait_exit()).await,
        Ok(Ok(_))
    )
}

/// Normalize a Windows drive-letter mountpoint (e.g. `"Z"`, `"Z:"`, `"Z:\\"`)
/// to `"Z:"`. Returns `None` for non-drive paths.
fn windows_drive_letter(mountpoint: &str) -> Option<String> {
    let trimmed = mountpoint.trim().trim_end_matches(['\\', '/']);
    let letter = trimmed.strip_suffix(':').unwrap_or(trimmed);
    if letter.len() == 1
        && letter
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
    {
        Some(format!("{}:", letter.to_ascii_uppercase()))
    } else {
        None
    }
}

#[cfg(any(windows, test))]
const DRIVE_UNMAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Internal env var set by `mount_manager` when spawning `aeroftp-cli mount`
/// so Windows drive mapping emits an unconditional machine-readable share
/// notice on stderr, independent of CLI `defaults.quiet` or `defaults.json`
/// settings (Greptile #1685 7AZ4uh).
pub const WINDOWS_MAPPED_SHARE_ENV: &str = "AEROFTP_MOUNT_REPORT_SHARE";

/// Machine-readable prefix emitted by `aeroftp-cli mount` on Windows when
/// `WINDOWS_MAPPED_SHARE_ENV=1` is set.
pub const WINDOWS_MAPPED_SHARE_PREFIX: &str = "AEROFTP_MAPPED_SHARE";

/// Parse the loopback WebDAV URL from the dedicated Windows mount channel.
pub fn parse_mapped_share_from_stderr_line(line: &str) -> Option<String> {
    let rest = line.strip_prefix(WINDOWS_MAPPED_SHARE_PREFIX)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut parts = rest.split_whitespace();
    windows_drive_letter(parts.next()?)?;
    let url = parts.next()?;
    let port = url
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| url.strip_prefix("http://localhost:"))?;
    if parts.next().is_some() || port.parse::<std::num::NonZeroU16>().is_err() {
        return None;
    }
    Some(url.to_string())
}

#[cfg(any(windows, test))]
async fn read_mapped_share(
    stderr: impl tokio::io::AsyncRead + Unpin,
    share_slot: &std::sync::Mutex<Option<String>>,
) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(share) = parse_mapped_share_from_stderr_line(&line) {
            let mut slot = share_slot.lock().unwrap_or_else(|p| p.into_inner());
            if slot.is_none() {
                *slot = Some(share);
            }
        }
    }
}

/// Confirm that the Windows `net use <drive>` target output refers to this
/// mount's exact loopback WebDAV root (`http://127.0.0.1:<port>`,
/// `\\127.0.0.1@<port>\DavWWWRoot`, or `\\127.0.0.1@<port>`), rejecting both
/// port-prefix collisions (`5100` vs `51001`) AND same-port subfolder mappings
/// (`\\127.0.0.1@45123\DavWWWRoot\other`; 7AYfRX, 7Aa1Qp).
#[cfg(any(windows, test))]
fn drive_target_matches_mount(query_output: &str, expected_share: &str) -> bool {
    let lower_expected = expected_share
        .trim()
        .trim_end_matches(['/', '\\'])
        .to_ascii_lowercase();
    if lower_expected.is_empty() {
        return false;
    }
    let mut allowed: Vec<String> = vec![lower_expected.clone()];
    if let Some(host_port) = lower_expected.strip_prefix("http://") {
        if let Some((host, port)) = host_port.rsplit_once(':') {
            allowed.push(format!("\\\\{}@{}\\davwwwroot", host, port));
            allowed.push(format!("\\\\{}@{}", host, port));
        }
    }
    for token in query_output.split_whitespace() {
        let candidate = token.trim_end_matches(['/', '\\']).to_ascii_lowercase();
        if allowed.iter().any(|exact| exact == &candidate) {
            return true;
        }
    }
    false
}

/// Wait boundedly for a short-lived cleanup subprocess (`net use`); on timeout
/// force-kill it and return an error so mount teardown never stalls Quit
/// indefinitely (CodeRabbit review 6213152952, mount_manager.rs:1069).
#[cfg(any(windows, test))]
async fn wait_drive_command_bounded<C: StoppableChild>(
    child: &mut C,
    timeout: std::time::Duration,
) -> Result<std::process::ExitStatus, String> {
    match tokio::time::timeout(timeout, child.wait_exit()).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(e)) => Err(format!("net use wait failed: {}", e)),
        Err(_) => {
            child.force_kill();
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), child.wait_exit()).await;
            Err(format!("net use timed out after {}s", timeout.as_secs()))
        }
    }
}

/// Interpret the output of `net use <drive>` cleanly: only an explicit
/// `ERROR_NOT_CONNECTED` (system error `2250`) confirms the drive is unmapped;
/// any other non-zero failure fails closed so retry state is never cleared on
/// transient inspection errors (review 6213921265, mount_manager.rs:1372).
#[cfg(any(windows, test))]
fn interpret_net_use_query_output(
    success: bool,
    stdout: &str,
    stderr: &str,
) -> Result<Option<String>, String> {
    if success {
        return Ok(Some(stdout.to_string()));
    }
    let combined = format!("{}\n{}", stderr, stdout);
    if combined.contains("2250") {
        return Ok(None);
    }
    let detail = if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        "net use query failed without error 2250".to_string()
    };
    Err(detail)
}

/// Legacy synchronous helper kept for direct unit coverage of drive-letter
/// parsing + fail-closed behavior.
#[cfg(test)]
fn unmap_windows_drive_with<F, G>(
    mountpoint: &str,
    run_unmap: F,
    still_mapped: G,
) -> Result<(), String>
where
    F: FnOnce(&str) -> Result<(), String>,
    G: FnOnce(&str) -> bool,
{
    let Some(drive) = windows_drive_letter(mountpoint) else {
        return Ok(());
    };
    match run_unmap(&drive) {
        Ok(()) => Ok(()),
        Err(err) => {
            if !still_mapped(&drive) {
                return Ok(());
            }
            Err(format!(
                "Failed to unmap Windows drive '{}': {}; retry unmount",
                drive, err
            ))
        }
    }
}

#[cfg(windows)]
async fn run_net_use_bounded(
    args: &[&str],
) -> Result<(std::process::ExitStatus, String, String), String> {
    use tokio::io::AsyncReadExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = tokio::process::Command::new("net");
    cmd.args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout_pipe.take() {
            let _ = s.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe.take() {
            let _ = s.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    });
    let mut wrapped = MountChild::Process(Box::new(child));
    let status = wait_drive_command_bounded(&mut wrapped, DRIVE_UNMAP_TIMEOUT).await?;
    let stdout = out_task.await.unwrap_or_default();
    let stderr = err_task.await.unwrap_or_default();
    Ok((status, stdout, stderr))
}

#[cfg(windows)]
async fn query_windows_drive_target(drive: &str) -> Result<Option<String>, String> {
    let (status, stdout, stderr) = run_net_use_bounded(&["use", drive]).await?;
    interpret_net_use_query_output(status.success(), &stdout, &stderr)
}

/// A matching drive needs manual cleanup. MPR cancels by drive letter or
/// cancels a deviceless connection by remote name. Neither form can cancel
/// a letter conditional on its current WebDAV target.
#[cfg(any(windows, test))]
async fn unmap_windows_drive_with_ops<Q, QFut>(
    mountpoint: &str,
    mapped_share: Option<&str>,
    mut query: Q,
) -> Result<(), String>
where
    Q: FnMut(String) -> QFut,
    QFut: std::future::Future<Output = Result<Option<String>, String>>,
{
    let (Some(drive), Some(expected)) = (windows_drive_letter(mountpoint), mapped_share) else {
        return Ok(());
    };

    // Confirm an apparent match before asking the user to disconnect it.
    // These are observations only. A remap after either cannot be affected.
    for _ in 0..2 {
        match query(drive.clone()).await {
            Ok(Some(current)) if drive_target_matches_mount(&current, expected) => {}
            Ok(_) => return Ok(()),
            Err(err) => {
                return Err(format!(
                    "Failed to inspect Windows drive '{}': {}; retry unmount",
                    drive, err
                ));
            }
        }
    }

    Err(format!(
        "Windows drive '{}' was last reported as {}. In File Explorer, verify that target before disconnecting the drive, then retry unmount.",
        drive, expected
    ))
}

#[cfg(windows)]
pub async fn unmap_windows_drive(
    mountpoint: &str,
    mapped_share: Option<&str>,
) -> Result<(), String> {
    unmap_windows_drive_with_ops(mountpoint, mapped_share, |drive| async move {
        query_windows_drive_target(&drive).await
    })
    .await
}

async fn finish_post_exit_unmap(
    id: &str,
    mountpoint: &str,
    mapped_share: Option<&str>,
) -> Result<(), String> {
    #[cfg(test)]
    let test_behavior = TEST_UNMAP_BEHAVIOR
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .cloned();
    #[cfg(test)]
    if let Some(behavior) = test_behavior {
        return unmap_windows_drive_with_ops(mountpoint, mapped_share, |_| {
            behavior
                .query_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Ok(behavior.current_target.clone()))
        })
        .await;
    }
    #[cfg(test)]
    if let Some(should_fail) = TEST_UNMAP_FAIL
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .copied()
    {
        return unmap_windows_drive_with(
            mountpoint,
            |_| {
                if should_fail {
                    Err("injected drive unmap failure".to_string())
                } else {
                    Ok(())
                }
            },
            |_| should_fail,
        );
    }
    #[cfg(windows)]
    {
        let _ = id;
        unmap_windows_drive(mountpoint, mapped_share).await
    }
    #[cfg(not(windows))]
    {
        let _ = (id, mountpoint, mapped_share);
        Ok(())
    }
}

/// Stop an active mount via SIGTERM (CLI handles graceful FUSE unmount).
pub async fn stop_mount(id: &str) -> Result<(), String> {
    match stop_mount_outcome(id).await {
        StopOutcome::Stopped => Ok(()),
        StopOutcome::NotRunning => Err(format!("Mount '{}' is not running", id)),
        StopOutcome::AlreadyStopping => Err(format!("Mount '{}' is already stopping", id)),
        StopOutcome::Failed(e) => Err(e),
    }
}

/// Request the graceful SIGTERM for a mount child through `send`, only when
/// `pid` names one single process: 0 and anything an `as` cast would wrap
/// into a process group never reach it.
#[cfg(unix)]
fn request_mount_sigterm(pid: u32, send: impl FnOnce(libc::pid_t)) {
    if let Some(raw_pid) = crate::util::pid::single_process_pid(pid) {
        send(raw_pid);
    }
}

/// Look again at the drive of a mount whose process is gone, with `id` already
/// in STOPPING, and drop its pending cleanup once the letter is free.
async fn recheck_pending_unmap(id: &str, pending: PendingUnmap) -> Result<(), String> {
    let unmap_res = match pending.drain_mapped_share().await {
        Ok(mapped_share) => {
            finish_post_exit_unmap(id, &pending.mountpoint, mapped_share.as_deref()).await
        }
        Err(e) => Err(e),
    };
    let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
    if unmap_res.is_ok() {
        PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
    }
    stopping.remove(id);
    unmap_res
}

/// [`stop_mount`] with a structured outcome, so callers never classify a stop
/// by searching the error text (a timeout error quotes the id).
async fn stop_mount_outcome(id: &str) -> StopOutcome {
    #[cfg(test)]
    if let Some(forced) = TEST_STOP_OUTCOME
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(id)
    {
        return forced;
    }
    enum StopTarget {
        Active(ActiveMount),
        PendingRetry(PendingUnmap),
        Immediate(StopOutcome),
    }
    let target = {
        let mut active = ACTIVE.lock().await;
        if let Some(entry) = active.remove(id) {
            let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
            if !stopping.insert(id.to_string()) {
                // Another stop owns the id: put the entry back and bail.
                active.insert(id.to_string(), entry);
                StopTarget::Immediate(StopOutcome::AlreadyStopping)
            } else {
                StopTarget::Active(entry)
            }
        } else {
            // A pending stop owns the id: its entry is out of ACTIVE but the
            // id is in STOPPING, so the mount is stopping, not gone.
            let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
            if stopping.contains(id) {
                StopTarget::Immediate(StopOutcome::AlreadyStopping)
            } else {
                // Inspect pending Windows drive cleanup for an exited mount.
                // A drive still pointing to its share requires manual disconnection.
                let pending = PENDING_UNMAP
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(id)
                    .cloned();
                if let Some(pending) = pending {
                    stopping.insert(id.to_string());
                    StopTarget::PendingRetry(pending)
                } else {
                    StopTarget::Immediate(StopOutcome::NotRunning)
                }
            }
        }
    };
    let mut entry = match target {
        StopTarget::Active(entry) => entry,
        StopTarget::Immediate(outcome) => return outcome,
        StopTarget::PendingRetry(pending) => {
            return match recheck_pending_unmap(id, pending).await {
                Ok(()) => StopOutcome::Stopped,
                Err(e) => StopOutcome::Failed(e),
            };
        }
    };

    #[cfg(test)]
    let force_teardown_failure = {
        let pause = TEST_STOP_PAUSE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.resume.notified().await;
            pause.force_teardown_failure
        } else {
            false
        }
    };
    #[cfg(not(test))]
    let force_teardown_failure = false;

    let exited = if force_teardown_failure {
        false
    } else {
        // Graceful: send SIGTERM, the CLI shutdown_signal handler unmounts.
        #[cfg(unix)]
        request_mount_sigterm(entry.pid, |raw_pid| {
            // SAFETY: request_mount_sigterm passes only a pid in 1..=pid_t::MAX, so SIGTERM targets that one process, never a group; kill takes no pointers.
            unsafe {
                libc::kill(raw_pid, libc::SIGTERM);
            }
        });

        // On Windows, terminate the WebDAV bridge, then inspect the drive
        // after reaping the child. Keep cleanup pending when the user still
        // needs to verify the target and disconnect it manually.
        #[cfg(windows)]
        {
            let _ = entry.child.start_kill();
        }

        // Wait up to 5s for graceful exit, then force-kill and wait up to 5s:
        // exit_app runs teardown inside quit, so an unreaped child must never
        // hang indefinitely (7AWzYU).
        wait_for_child_exit_bounded(&mut entry.child, STOP_GRACEFUL_TIMEOUT, STOP_KILL_TIMEOUT)
            .await
    };
    if !exited {
        let mut active = ACTIVE.lock().await;
        // Never replace an entry another start created: while STOPPING holds
        // the id no start can, but check anyway (7AOzGE). Clear STOPPING in
        // the SAME critical section (ACTIVE -> STOPPING lock order) so a
        // concurrent list refresh cannot reap the restored child before
        // STOPPING clears and lose its own STOPPING reservation (7AaEWo).
        if !active.contains_key(id) {
            active.insert(id.to_string(), entry);
        }
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        drop(active);
        return StopOutcome::Failed(format!(
            "Mount '{}' did not exit in time; retry unmount",
            id
        ));
    }
    let unmap_res = match entry.drain_mapped_share().await {
        Ok(mapped_share) => {
            finish_post_exit_unmap(id, &entry.mountpoint, mapped_share.as_deref()).await
        }
        Err(e) => Err(e),
    };
    if let Err(e) = unmap_res {
        let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string(), entry.into_pending_unmap());
        stopping.remove(id);
        return StopOutcome::Failed(e);
    }
    {
        let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        stopping.remove(id);
    }

    StopOutcome::Stopped
}

/// Whether a drive of this app is mounted, or is about to be, or is still to
/// be disconnected. Stops nothing: a mount whose process ended by itself, or
/// whose letter the user disconnected in the meantime, no longer counts.
#[cfg(any(windows, test))]
pub async fn has_mounted_drives() -> bool {
    // Moves the mounts that ended by themselves out of ACTIVE.
    list_with_status_for(MountRegistry::default()).await;
    let Some(pending) = letters_left_without_a_mount().await else {
        return true;
    };
    for id in pending {
        // Its process is gone: this only looks at the drive letter again. The
        // same mount may have been freed and started meanwhile, so it is not
        // left to `stop_mount_outcome`, which would end the new process.
        let left = {
            let active = ACTIVE.lock().await;
            let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
            let starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
            if active.contains_key(&id) || stopping.contains(&id) || starting.contains(&id) {
                return true;
            }
            let left = PENDING_UNMAP
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id)
                .cloned();
            if left.is_some() {
                stopping.insert(id.clone());
            }
            left
        };
        if let Some(left) = left {
            if recheck_pending_unmap(&id, left).await.is_err() {
                return true;
            }
        }
    }
    // Another mount may have started while the letters were looked at.
    !matches!(letters_left_without_a_mount().await, Some(left) if left.is_empty())
}

/// The mounts whose process is gone and whose letter may be left, `None` while
/// any mount runs, starts or stops.
#[cfg(any(windows, test))]
async fn letters_left_without_a_mount() -> Option<Vec<String>> {
    let active = ACTIVE.lock().await;
    let stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
    let starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
    if !active.is_empty() || !stopping.is_empty() || !starting.is_empty() {
        return None;
    }
    let pending_unmap = PENDING_UNMAP.lock().unwrap_or_else(|p| p.into_inner());
    Some(pending_unmap.keys().cloned().collect())
}

/// Snapshot of every known config + its current runtime state.
pub async fn list_with_status() -> Vec<(MountConfig, MountStatus)> {
    list_with_status_for(load_registry()).await
}

async fn list_with_status_for(registry: MountRegistry) -> Vec<(MountConfig, MountStatus)> {
    let mut out = Vec::with_capacity(registry.mounts.len());
    let mut active = ACTIVE.lock().await;

    // First pass: reap dead children to refresh state and perform post-exit
    // Windows drive cleanup for late exits (outside-diff mount_manager.rs:1289).
    // Transfer each reaped id atomically from ACTIVE to STOPPING (under
    // ACTIVE -> STOPPING lock order) before awaiting `finish_post_exit_unmap`,
    // so concurrent `stop_all`, `start_mount`, or `stop_and_delete_config`
    // cannot observe an unguarded gap while drive unmap runs.
    let mut dead_entries: Vec<(String, ActiveMount)> = Vec::new();
    let mut dead_ids: Vec<String> = Vec::new();
    for (id, mount) in active.iter_mut() {
        if let Ok(Some(_status)) = mount.child.try_wait() {
            dead_ids.push(id.clone());
        }
    }
    if !dead_ids.is_empty() {
        let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        for id in dead_ids {
            if let Some(mount) = active.remove(&id) {
                stopping.insert(id.clone());
                dead_entries.push((id, mount));
            }
        }
    }
    drop(active);

    for (id, mut mount) in dead_entries {
        let unmap_err = match mount.drain_mapped_share().await {
            Ok(mapped_share) => {
                finish_post_exit_unmap(&id, &mount.mountpoint, mapped_share.as_deref())
                    .await
                    .is_err()
            }
            Err(_) => true,
        };
        let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        if unmap_err {
            PENDING_UNMAP
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(id.clone(), mount.into_pending_unmap());
        }
        stopping.remove(&id);
    }

    // Lock order: ACTIVE -> STOPPING -> STARTING -> PENDING_UNMAP.
    let active = ACTIVE.lock().await;
    let stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
    let starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
    let pending_unmap = PENDING_UNMAP.lock().unwrap_or_else(|p| p.into_inner());
    for cfg in registry.mounts {
        let status = if let Some(am) = active.get(&cfg.id) {
            MountStatus {
                id: cfg.id.clone(),
                state: MountState::Running,
                pid: Some(am.pid),
                started_at: Some(am.started_at.clone()),
                error: None,
            }
        } else if stopping.contains(&cfg.id) {
            MountStatus {
                id: cfg.id.clone(),
                state: MountState::Unmounting,
                pid: None,
                started_at: None,
                error: None,
            }
        } else if starting.contains(&cfg.id) {
            MountStatus {
                id: cfg.id.clone(),
                state: MountState::Starting,
                pid: None,
                started_at: None,
                error: None,
            }
        } else if let Some(pending) = pending_unmap.get(&cfg.id) {
            // Expose pending Windows drive cleanup so refreshing Mount Manager
            // keeps the retry-unmount action visible (Greptile 7AX0Qr).
            MountStatus {
                id: cfg.id.clone(),
                state: MountState::Unmounting,
                pid: None,
                started_at: None,
                error: Some(format!(
                    "Drive cleanup pending for '{}'; retry unmount",
                    pending.mountpoint
                )),
            }
        } else {
            MountStatus {
                id: cfg.id.clone(),
                state: MountState::Stopped,
                pid: None,
                started_at: None,
                error: None,
            }
        };
        out.push((cfg, status));
    }
    out
}

/// Open the mountpoint in the OS file manager. The mount must already be active.
pub async fn open_in_explorer(id: &str) -> Result<(), String> {
    let registry = load_registry();
    let cfg = registry
        .mounts
        .iter()
        .find(|m| m.id == id)
        .cloned()
        .ok_or_else(|| format!("Mount config '{}' not found", id))?;

    let active = ACTIVE.lock().await;
    if !active.contains_key(id) {
        return Err(format!("Mount '{}' is not running", cfg.name));
    }
    drop(active);

    let target = cfg.mountpoint.clone();

    #[cfg(target_os = "linux")]
    let result = std::process::Command::new("xdg-open").arg(&target).spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&target).spawn();
    #[cfg(windows)]
    let result = std::process::Command::new("explorer").arg(&target).spawn();

    result
        .map(|_| ())
        .map_err(|e| format!("Failed to open file manager: {}", e))
}

/// Stop every active mount (used on app quit). Waits boundedly for any
/// in-flight `STARTING` mount spawns to settle, then collects the union of
/// `ACTIVE`, `STOPPING`, `STARTING`, and `PENDING_UNMAP` (under `ACTIVE` ->
/// `STOPPING` -> `STARTING` -> `PENDING_UNMAP` lock order) so spawning,
/// mid-teardown, or pending-drive-cleanup mounts remain retryable and keep quit
/// open without leaving orphan children behind (outside-diff
/// mount_manager.rs:958, Greptile 7AXqT5).
pub async fn stop_all() -> Result<(), Vec<String>> {
    stop_all_with_starting_wait(std::time::Duration::from_secs(5)).await
}

async fn stop_all_with_starting_wait(
    starting_wait: std::time::Duration,
) -> Result<(), Vec<String>> {
    let deadline = tokio::time::Instant::now() + starting_wait;
    loop {
        let has_starting = {
            let _active = ACTIVE.lock().await;
            let _stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
            let starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
            !starting.is_empty()
        };
        if !has_starting || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let (ids, mut still_starting): (Vec<String>, std::collections::HashSet<String>) = {
        let active = ACTIVE.lock().await;
        let stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        let starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
        let pending_unmap = PENDING_UNMAP.lock().unwrap_or_else(|p| p.into_inner());
        let mut seen: std::collections::HashSet<String> = active.keys().cloned().collect();
        seen.extend(stopping.iter().cloned());
        seen.extend(pending_unmap.keys().cloned());
        (seen.into_iter().collect(), starting.clone())
    };
    let mut failures = Vec::new();
    for id in &still_starting {
        failures.push(format!("Mount '{}' is starting; retry quit", id));
    }
    for id in ids {
        match stop_mount_outcome(&id).await {
            StopOutcome::Stopped | StopOutcome::NotRunning => {}
            StopOutcome::AlreadyStopping => {
                failures.push(format!("Mount '{}' is already stopping", id));
            }
            StopOutcome::Failed(e) => failures.push(e),
        }
    }
    // Recheck `STARTING` after stopping active mounts so no newly spawned
    // child slips past quit teardown.
    {
        let _active = ACTIVE.lock().await;
        let _stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        let starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
        for id in starting.iter() {
            if still_starting.insert(id.clone()) {
                failures.push(format!("Mount '{}' is starting; retry quit", id));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

// ── Autostart (Phase B) ────────────────────────────────────────────────────

/// Install an OS-level autostart entry that mounts on user login. On Linux
/// uses a systemd-user service; on Windows a Task Scheduler task of this user.
///
/// Master-password vault mode is incompatible with unattended autostart since
/// the daemon cannot prompt for a password. The caller must surface this to
/// the user via [`autostart_blocked_reason`].
///
/// `start_now` also starts the mount where the system can (Linux). Without it
/// an entry already there is only rewritten: a mount that is running keeps
/// running as it is, one that is stopped stays stopped, and the new settings
/// count from the next start.
pub fn install_autostart(id: &str, start_now: bool) -> Result<(), String> {
    let cfg = config_to_start(id)?;

    if let Some(reason) = autostart_blocked_reason() {
        return Err(reason);
    }

    let cli = locate_cli()?;
    install_autostart_with(
        &cfg,
        &load_registry().mounts,
        read_installed_legacy_autostart_unit(id).as_deref(),
        start_now,
        uninstall_autostart_slot_platform,
        |mount, start| install_autostart_platform(&cli, mount, start),
    )
}

/// Install the entry of `cfg` in its own slot, and take away the one an older
/// release left for it in the slot shared by the ids that look alike: it would
/// still start the mount as it was before the edit. `legacy_unit` is the entry
/// in that slot, where the system lets it be read. One of another of `mounts`
/// stays; one that names none of them as they are now is written again for the
/// other mount that starts at login from that slot.
fn install_autostart_with(
    cfg: &MountConfig,
    mounts: &[MountConfig],
    legacy_unit: Option<&str>,
    start_now: bool,
    remove_slot: impl FnOnce(&str, bool) -> Result<(), String>,
    install: impl Fn(&MountConfig, bool) -> Result<(), String>,
) -> Result<(), String> {
    let legacy_slot = legacy_autostart_slot_key(&cfg.id);
    if unique_autostart_slot_key(&cfg.id) != legacy_slot {
        let others: Vec<&MountConfig> = mounts.iter().filter(|m| m.id != cfg.id).collect();
        let sharing = others
            .iter()
            .find(|m| m.auto_start && legacy_autostart_slot_key(&m.id) == legacy_slot);
        let kept = match legacy_unit {
            Some(unit) => legacy_unit_is_of_one_of(unit, &others),
            None => sharing.is_some(),
        };
        if !kept {
            // A mount that is running runs on, as when its entry is rewritten.
            remove_slot(&legacy_slot, start_now)?;
            if let Some(other) = sharing {
                install(other, false)?;
            }
        }
    }
    install(cfg, start_now)
}

#[cfg(any(target_os = "linux", test))]
fn legacy_unit_is_of_one_of(unit: &str, mounts: &[&MountConfig]) -> bool {
    autostart_unit_owner_id(unit, mounts).is_some_and(|id| mounts.iter().any(|m| m.id == id))
}

/// Only Linux reads the entry back.
#[cfg(not(any(target_os = "linux", test)))]
fn legacy_unit_is_of_one_of(_unit: &str, _mounts: &[&MountConfig]) -> bool {
    false
}

fn read_installed_legacy_autostart_unit(id: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(legacy_unit_path(id)).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = id;
        None
    }
}

fn apply_autostart_delete_action(deleted_id: &str, action: AutostartDeleteAction) {
    match action {
        AutostartDeleteAction::None => {}
        AutostartDeleteAction::Uninstall {
            remove_unique,
            remove_legacy,
        } => {
            if remove_unique {
                let _ =
                    uninstall_autostart_slot_platform(&unique_autostart_slot_key(deleted_id), true);
            }
            if remove_legacy {
                let _ =
                    uninstall_autostart_slot_platform(&legacy_autostart_slot_key(deleted_id), true);
            }
        }
        AutostartDeleteAction::ReplaceLegacyWith {
            remove_unique,
            replacement,
        } => {
            if remove_unique {
                let _ =
                    uninstall_autostart_slot_platform(&unique_autostart_slot_key(deleted_id), true);
            }
            // Replace the shared legacy unit with the surviving mount so the
            // deleted mount's folder is never mounted at next login (7AbgmR).
            let _ = uninstall_autostart_slot_platform(&legacy_autostart_slot_key(deleted_id), true);
            if let Ok(cli) = locate_cli() {
                let _ = install_autostart_platform(&cli, &replacement, true);
            }
        }
    }
}

/// Remove the OS-level autostart entry for this mount, inspecting the installed
/// legacy unit's actual owner so a colliding surviving mount is never stripped
/// AND a legacy unit that targeted the deleted mount is removed or replaced
/// (7Aa1Qo, 7AbgmR).
pub fn uninstall_autostart(id: &str) -> Result<(), String> {
    let unique_slot = unique_autostart_slot_key(id);
    let legacy_slot = legacy_autostart_slot_key(id);
    if unique_slot != legacy_slot {
        uninstall_autostart_slot_platform(&unique_slot, true)?;
    }
    let registry = load_registry();
    let colliding_survivor = registry
        .mounts
        .iter()
        .find(|m| m.id != id && m.auto_start && legacy_autostart_slot_key(&m.id) == legacy_slot);
    if let Some(survivor) = colliding_survivor {
        // Inspect the legacy unit on disk (Linux): if it already belongs to the
        // surviving mount, keep it untouched; if it belonged to the deleted
        // mount, replace it with the surviving mount's unit!
        #[cfg(target_os = "linux")]
        if let Some(contents) = read_installed_legacy_autostart_unit(id) {
            let candidates: Vec<&MountConfig> = registry.mounts.iter().collect();
            let owned_by_survivor = autostart_unit_owner_id(&contents, &candidates)
                .is_some_and(|owner| owner != id && registry.mounts.iter().any(|m| m.id == owner));
            if !owned_by_survivor {
                let _ = uninstall_autostart_slot_platform(&legacy_slot, true);
                if let Ok(cli) = locate_cli() {
                    let _ = install_autostart_platform(&cli, survivor, true);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = survivor;
        return Ok(());
    }
    uninstall_autostart_slot_platform(&legacy_slot, true)
}

/// Returns Some(reason) if autostart cannot be installed in the current
/// vault configuration. None means autostart is OK to install.
pub fn autostart_blocked_reason() -> Option<String> {
    if CredentialStore::is_master_mode() {
        Some(
            "Autostart is unavailable while the vault is in master-password mode. \
             Disable the master password under Security settings, or unlock the \
             mount manually after launching AeroFTP."
                .to_string(),
        )
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn unit_path_for_slot(slot: &str) -> PathBuf {
    let base = dirs::config_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")));
    base.join("systemd")
        .join("user")
        .join(format!("aeroftp-mount-{}.service", slot))
}

#[cfg(target_os = "linux")]
fn legacy_unit_path(id: &str) -> PathBuf {
    unit_path_for_slot(&legacy_autostart_slot_key(id))
}

#[cfg(any(target_os = "linux", test))]
fn render_systemd_unit(cli: &std::path::Path, cfg: &MountConfig) -> String {
    let mut exec = format!(
        "{} --profile {} mount {} _ {} --cache-ttl {}",
        shell_escape_autostart(&cli.to_string_lossy()),
        shell_escape_autostart(&cfg.profile),
        shell_escape_autostart(&cfg.mountpoint),
        shell_escape_autostart(&cfg.remote_path),
        cfg.cache_ttl,
    );
    if cfg.read_only {
        exec.push_str(" --read-only");
    }
    if cfg.allow_other {
        exec.push_str(" --allow-other");
    }
    if let Some(account) = &cfg.account {
        exec.push_str(&format!(" --account {}", shell_escape_autostart(account)));
    }
    format!(
        "[Unit]\n\
         # AeroFTP-Mount-ID: {id}\n\
         Description=AeroFTP mount: {name}\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         Restart=on-failure\n\
         RestartSec=10\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        id = cfg.id.replace('\n', " "),
        name = cfg.name.replace('\n', " "),
        exec = exec,
    )
}

#[cfg(target_os = "linux")]
fn install_autostart_platform(
    cli: &std::path::Path,
    cfg: &MountConfig,
    start_now: bool,
) -> Result<(), String> {
    let slot = unique_autostart_slot_key(&cfg.id);
    install_systemd_unit(
        &unit_path_for_slot(&slot),
        &format!("aeroftp-mount-{slot}.service"),
        &render_systemd_unit(cli, cfg),
        start_now,
        run_systemctl,
    )
}

/// Write `unit` to `path` and enable it; `systemctl` runs the command.
#[cfg(target_os = "linux")]
fn install_systemd_unit(
    path: &Path,
    unit_name: &str,
    unit: &str,
    start_now: bool,
    systemctl: impl Fn(&[&str]) -> Result<(), String>,
) -> Result<(), String> {
    let first = !path.exists();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create systemd-user dir: {}", e))?;
    }
    std::fs::write(path, unit).map_err(|e| format!("Cannot write systemd unit: {}", e))?;

    let enabled = systemctl(&["--user", "daemon-reload"])
        .and_then(|()| systemctl(&systemd_args("enable", unit_name, start_now)));
    if enabled.is_err() && first {
        // The caller is told that there is no login entry: leave none.
        let _ = remove_systemd_unit(path, unit_name, start_now, systemctl);
    }
    enabled
}

/// `enable` with `--now` starts a unit that is stopped, and leaves a running
/// one as it is; `disable` without it lets a running one run on.
#[cfg(any(target_os = "linux", test))]
fn systemd_args<'a>(verb: &'a str, unit_name: &'a str, now: bool) -> Vec<&'a str> {
    let mut args = vec!["--user", verb];
    if now {
        args.push("--now");
    }
    args.push(unit_name);
    args
}

/// Remove the entry in `slot`; `stop` also stops the mount it started.
#[cfg(target_os = "linux")]
fn uninstall_autostart_slot_platform(slot: &str, stop: bool) -> Result<(), String> {
    remove_systemd_unit(
        &unit_path_for_slot(slot),
        &format!("aeroftp-mount-{slot}.service"),
        stop,
        run_systemctl,
    )
}

#[cfg(target_os = "linux")]
fn remove_systemd_unit(
    path: &Path,
    unit_name: &str,
    stop: bool,
    systemctl: impl Fn(&[&str]) -> Result<(), String>,
) -> Result<(), String> {
    let _ = systemctl(&systemd_args("disable", unit_name, stop));
    if path.exists() {
        std::fs::remove_file(path).map_err(|e| format!("Cannot remove systemd unit: {}", e))?;
    }
    let _ = systemctl(&["--user", "daemon-reload"]);
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_systemctl(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|e| format!("systemctl invocation failed: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn task_name_for_slot(slot: &str) -> String {
    format!("AeroFTP-Mount-{}", slot)
}

/// The exe path written into the login task. In a packaged (MSIX)
/// build the install folder under WindowsApps changes at every Store update
/// and is read-only, so the task must point at the stable execution alias
/// created by the manifest (%LOCALAPPDATA%\Microsoft\WindowsApps\aeroftp-cli.exe).
/// Pure for tests; the Windows caller passes the live LOCALAPPDATA value.
#[cfg(any(windows, test))]
pub(crate) fn autostart_cli_display(
    packaged: bool,
    cli: &std::path::Path,
    local_app_data: Option<&str>,
) -> Result<String, String> {
    if packaged {
        let base = local_app_data.ok_or_else(|| {
            "packaged build needs %LOCALAPPDATA% to resolve the aeroftp-cli execution alias"
                .to_string()
        })?;
        // Build the Windows path as a string: Path::join would use the host
        // separator, which is '/' on the Linux CI that runs these tests.
        Ok(format!(
            "{}\\Microsoft\\WindowsApps\\aeroftp-cli.exe",
            base.trim_end_matches(['\\', '/'])
        ))
    } else {
        Ok(cli.display().to_string())
    }
}

#[cfg(windows)]
fn install_autostart_platform(
    cli: &std::path::Path,
    cfg: &MountConfig,
    _start_now: bool,
) -> Result<(), String> {
    let cli_display = autostart_cli_display(
        crate::windows_packaging::is_packaged(),
        cli,
        std::env::var("LOCALAPPDATA").ok().as_deref(),
    )?;
    let mut arguments = format!(
        "--profile {} mount {} _ {} --cache-ttl {}",
        quoted_argument(&cfg.profile),
        quoted_argument(&cfg.mountpoint),
        quoted_argument(&cfg.remote_path),
        cfg.cache_ttl,
    );
    if cfg.read_only {
        arguments.push_str(" --read-only");
    }
    if let Some(account) = &cfg.account {
        arguments.push_str(&format!(" --account {}", quoted_argument(account)));
    }
    let task = task_name_for_slot(&unique_autostart_slot_key(&cfg.id));
    let sidecar = sidecar_path();
    let folder = sidecar.parent().unwrap_or_else(|| Path::new("."));
    create_login_task(folder, &task, &cli_display, &arguments)
}

/// `value` as one argument of a Windows command line. `upsert_config` refuses a
/// `"` in these fields; one that got here anyway is dropped, so that it cannot
/// end the argument. A `\` before the closing quote is doubled for the same reason.
#[cfg(any(windows, test))]
fn quoted_argument(value: &str) -> String {
    let value = value.replace('"', "");
    let ends_with = value.len() - value.trim_end_matches('\\').len();
    format!("\"{value}{}\"", "\\".repeat(ends_with))
}

/// The login task of a mount, for Task Scheduler. It starts when `user` signs in,
/// and only then: a task for the sign-in of anyone can be made only by an
/// administrator. It has the rights of a normal program, and keeps running for
/// longer than three days and on battery, which the defaults of Windows stop.
#[cfg(any(windows, test))]
fn render_login_task(user: &str, command: &str, arguments: &str) -> String {
    use quick_xml::escape::escape;
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        user = escape(user),
        command = escape(command),
        arguments = escape(arguments),
    )
}

/// Make the login task `task` of the current user, or replace it. Windows reads
/// it from a file, which is in `folder` only for that time.
#[cfg(windows)]
fn create_login_task(
    folder: &Path,
    task: &str,
    command: &str,
    arguments: &str,
) -> Result<(), String> {
    use std::io::Write;
    let user = crate::cloud_filter_packaged::current_user_sid()?;
    let xml = render_login_task(&user, command, arguments);
    let not_written = |e: std::io::Error| format!("Cannot write the login task {task}: {e}");
    std::fs::create_dir_all(folder).map_err(not_written)?;
    let mut file = tempfile::Builder::new()
        .prefix(".aeroftp-login-task-")
        .suffix(".xml")
        .tempfile_in(folder)
        .map_err(not_written)?;
    let utf16: Vec<u8> = std::iter::once(0xFEFF)
        .chain(xml.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    file.write_all(&utf16).map_err(not_written)?;
    // Closed for schtasks, which cannot read a file open for writing. It is
    // deleted when `file` goes, whatever happens below.
    let file = file.into_temp_path();
    // #351: hidden_command avoids a console window flash on Windows.
    let output = crate::hidden_command("schtasks")
        .args(["/Create", "/TN", task, "/F", "/XML"])
        .arg(&file)
        .output()
        .map_err(|e| format!("schtasks invocation failed: {}", e))?;
    if output.status.success() {
        return Ok(());
    }
    let earlier = match std::fs::metadata(login_task_file(task)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "",
        _ => " An earlier one is still there and starts the mount as it was before. If AeroFTP made it while running as administrator, open AeroFTP as administrator to change it, or delete it in Task Scheduler.",
    };
    Err(format!(
        "Windows did not create the login task {task}, so this change does not apply when you sign in.{earlier} {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

#[cfg(windows)]
fn uninstall_autostart_slot_platform(slot: &str, _stop: bool) -> Result<(), String> {
    let task = task_name_for_slot(slot);
    // #351: hidden_command avoids a console window flash on Windows.
    let output = crate::hidden_command("schtasks")
        .args(["/Delete", "/TN", &task, "/F"])
        .output()
        .map_err(|e| format!("schtasks invocation failed: {}", e))?;
    let refused = (!output.status.success()).then(|| {
        let reason = String::from_utf8_lossy(&output.stderr);
        format!(
            "Windows did not delete the login task {task}, so it still runs when you sign in. Delete it in Task Scheduler. {}",
            reason.trim()
        )
    });
    login_task_removed(refused, std::fs::metadata(login_task_file(&task)))
}

/// Where Windows keeps a task of the root folder.
#[cfg(windows)]
fn login_task_file(task: &str) -> PathBuf {
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(windows).join(r"System32\Tasks").join(task)
}

/// The outcome of a removal that Windows `refused`, given what is left of the
/// task. `schtasks` fails with the same code for a task that is not there,
/// which is nothing to remove, and for one it may not delete. The words of its
/// error follow the language of Windows, so the file of the task decides, and
/// only a file that is surely missing is a task that is gone.
#[cfg(any(windows, test))]
fn login_task_removed<T>(refused: Option<String>, left: std::io::Result<T>) -> Result<(), String> {
    match (refused, left) {
        (None, _) => Ok(()),
        (Some(_), Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        (Some(reason), _) => Err(reason),
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn install_autostart_platform(
    _cli: &std::path::Path,
    _cfg: &MountConfig,
    _start_now: bool,
) -> Result<(), String> {
    Err("Autostart is not supported on this platform yet".to_string())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn uninstall_autostart_slot_platform(_slot: &str, _stop: bool) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An install that systemd refuses leaves no login entry that was not there,
    /// and leaves one that was.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_login_entry_is_removed_only_when_it_is_new() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("user").join("mount.service");
        for refused in ["daemon-reload", "enable"] {
            let systemctl = |args: &[&str]| match args.contains(&refused) {
                true => Err(format!("{refused} refused")),
                false => Ok(()),
            };
            let install =
                |unit: &str| install_systemd_unit(&path, "mount.service", unit, true, systemctl);
            assert_eq!(install("new"), Err(format!("{refused} refused")));
            assert!(!path.exists(), "{refused}: a login entry is left");

            std::fs::write(&path, "old").unwrap();
            assert!(install("changed").is_err());
            assert!(path.exists(), "{refused}: the entry of before is gone");
            std::fs::remove_file(&path).unwrap();
        }
        install_systemd_unit(&path, "mount.service", "new", true, |_| Ok(())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    /// The pids `request_mount_sigterm` asks to signal, recorded instead of sent.
    #[cfg(unix)]
    fn mount_sigterm_requests(pid: u32) -> Vec<libc::pid_t> {
        let mut sent = Vec::new();
        request_mount_sigterm(pid, |raw_pid| sent.push(raw_pid));
        sent
    }

    #[cfg(unix)]
    #[test]
    fn a_mount_stop_requests_sigterm_only_for_a_single_process_pid() {
        assert_eq!(mount_sigterm_requests(4242), vec![4242]);
        assert_eq!(
            mount_sigterm_requests(libc::pid_t::MAX as u32),
            vec![libc::pid_t::MAX]
        );
        assert!(mount_sigterm_requests(0).is_empty(), "0 is our own group");
        assert!(
            mount_sigterm_requests(libc::pid_t::MAX as u32 + 1).is_empty(),
            "pid_t::MAX + 1 would wrap to a negative group id"
        );
        assert!(
            mount_sigterm_requests(u32::MAX).is_empty(),
            "u32::MAX would wrap to -1, every signalable process"
        );
    }

    /// Serialize tests that touch global `ACTIVE`, `STOPPING`, or `stop_all()`
    /// so parallel `cargo test` runs never interfere with each other's mounts.
    static TEST_ACTIVE_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));

    /// A mount kept its old login task while the app said that it was removed.
    #[test]
    fn a_login_task_that_windows_does_not_delete_is_an_error() {
        use std::io::{Error, ErrorKind};
        let refused = || Some("Access is denied".to_string());
        assert!(login_task_removed(None, Ok(())).is_ok());
        assert!(login_task_removed::<()>(refused(), Err(Error::from(ErrorKind::NotFound))).is_ok());
        assert_eq!(
            login_task_removed(refused(), Ok(())),
            Err(refused().unwrap())
        );
        // A task that cannot even be read is still there.
        let hidden = Err(Error::from(ErrorKind::PermissionDenied));
        assert!(login_task_removed::<()>(refused(), hidden).is_err());
    }

    /// The same on a real Windows: the file of the task tells if it is there.
    #[cfg(windows)]
    #[test]
    fn a_login_task_is_removed_and_one_that_is_not_there_is_no_error() {
        let slot = format!("test-{}", uuid::Uuid::new_v4());
        let task = task_name_for_slot(&slot);
        uninstall_autostart_slot_platform(&slot, true).expect("nothing to remove");
        let folder = tempfile::tempdir().unwrap();
        create_login_task(folder.path(), &task, "cmd", "/c exit").expect("setup: the task is made");
        let there = login_task_file(&task).exists();
        let removed = uninstall_autostart_slot_platform(&slot, true);
        assert!(
            there,
            "{} is where Windows keeps it",
            login_task_file(&task).display()
        );
        removed.expect("the task goes");
        assert!(!login_task_file(&task).exists());
    }

    /// A login entry written before each mount had a slot of its own is taken
    /// away when the mount gets its new one: it would start the mount as it was
    /// before the edit. The entry of another mount in that slot is not.
    #[test]
    fn a_new_login_entry_takes_away_the_one_of_an_older_release() {
        let dir = tempfile::tempdir().unwrap();
        let mount = |id: &str, remote: &str| MountConfig {
            auto_start: true,
            remote_path: remote.to_string(),
            ..test_mount(id, dir.path())
        };
        let old_unit = |of: &MountConfig| {
            render_systemd_unit(std::path::Path::new("/usr/bin/aeroftp-cli"), of)
                .lines()
                .filter(|line| !line.starts_with("# AeroFTP-Mount-ID:"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let edited = mount("my.docs", "/new");
        let before = old_unit(&mount("my.docs", "/old"));
        let other = mount("my_docs", "/other");
        let others_unit = old_unit(&other);
        let both = [edited.clone(), other.clone()];
        let done = |mounts: &[MountConfig], unit: Option<&str>, start_now: bool| {
            let steps = std::cell::RefCell::new(Vec::new());
            install_autostart_with(
                &edited,
                mounts,
                unit,
                start_now,
                |slot, stop| {
                    steps.borrow_mut().push(format!("remove {slot} {stop}"));
                    Ok(())
                },
                |of, start| {
                    steps
                        .borrow_mut()
                        .push(format!("install {} {start}", of.id));
                    Ok(())
                },
            )
            .unwrap();
            steps.into_inner()
        };
        let alone = &both[..1];
        assert_eq!(
            done(alone, Some(&before), false),
            ["remove my_docs false", "install my.docs false"]
        );
        assert_eq!(
            done(alone, None, true),
            ["remove my_docs true", "install my.docs true"],
            "a system that does not say what the entry starts"
        );
        for kept in [Some(others_unit.as_str()), None] {
            assert_eq!(done(&both, kept, false), ["install my.docs false"]);
        }
        assert_eq!(
            done(&both, Some(&before), false),
            [
                "remove my_docs false",
                "install my_docs false",
                "install my.docs false"
            ],
            "the slot goes back to the mount named so"
        );
        // An id that is its own slot has nothing left elsewhere.
        assert_eq!(unique_autostart_slot_key(&other.id), "my_docs");
    }

    #[test]
    fn a_rewritten_login_entry_does_not_start_the_mount() {
        assert_eq!(
            systemd_args("enable", "m.service", false),
            ["--user", "enable", "m.service"]
        );
        assert_eq!(
            systemd_args("enable", "m.service", true),
            ["--user", "enable", "--now", "m.service"]
        );
    }

    #[test]
    fn packaged_autostart_uses_the_windowsapps_alias() {
        let cli = std::path::Path::new(
            r"C:\Program Files\WindowsApps\AxpdevLab.AeroFTP_4.2.7.0_x64__abc\aeroftp-cli.exe",
        );
        // unpackaged: the located cli path is used as-is
        assert_eq!(
            autostart_cli_display(false, cli, None).unwrap(),
            cli.display().to_string()
        );
        // packaged: the stable per-user alias, not the versioned WindowsApps path
        assert_eq!(
            autostart_cli_display(true, cli, Some(r"C:\Users\u\AppData\Local")).unwrap(),
            r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\aeroftp-cli.exe"
        );
        // packaged without LOCALAPPDATA: explicit error, never a broken /TR
        assert!(autostart_cli_display(true, cli, None).is_err());
    }

    #[test]
    fn validate_mountpoint_rejects_empty() {
        assert!(validate_mountpoint("").is_err());
        assert!(validate_mountpoint("   ").is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn validate_mountpoint_requires_absolute_unix() {
        assert!(validate_mountpoint("relative/path").is_err());
        assert!(validate_mountpoint("/tmp/aeroftp").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn validate_mountpoint_requires_drive_letter_windows() {
        assert!(validate_mountpoint("Z:").is_ok());
        assert!(validate_mountpoint("Z").is_ok());
        assert!(validate_mountpoint("/tmp").is_err());
        assert!(validate_mountpoint("ABC").is_err());
    }

    #[test]
    fn suggest_mountpoint_sanitizes_profile() {
        let s = suggest_mountpoint("My Server / Test");
        // Should not crash; should produce something parseable.
        assert!(!s.is_empty());
    }

    /// CodeRabbit #1685 (7AWzYU): test the production bounded wait logic with a
    /// controlled tokio clock:
    /// 1) A wait that never resolves invokes force_kill once and returns false
    ///    after bounded waits without hanging.
    /// 2) A wait that resolves before the graceful deadline returns true
    ///    without calling force_kill.
    /// 3) A wait that resolves after force_kill returns true.
    #[tokio::test(start_paused = true)]
    async fn wait_for_child_exit_bounded_handles_never_resolving_and_timely_exits() {
        enum Mode {
            NeverResolves,
            GracefulIn(std::time::Duration),
            ExitsAfterKillIn(std::time::Duration),
        }
        struct FakeChild {
            mode: Mode,
            kills: usize,
        }
        fn ok_status() -> std::process::ExitStatus {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                std::process::ExitStatus::from_raw(0)
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::ExitStatusExt;
                std::process::ExitStatus::from_raw(0)
            }
        }
        impl StoppableChild for FakeChild {
            async fn wait_exit(&mut self) -> std::io::Result<std::process::ExitStatus> {
                match self.mode {
                    Mode::NeverResolves => std::future::pending().await,
                    Mode::GracefulIn(d) => {
                        tokio::time::sleep(d).await;
                        Ok(ok_status())
                    }
                    Mode::ExitsAfterKillIn(d) => {
                        if self.kills == 0 {
                            std::future::pending().await
                        } else {
                            tokio::time::sleep(d).await;
                            Ok(ok_status())
                        }
                    }
                }
            }
            fn force_kill(&mut self) {
                self.kills += 1;
            }
        }

        // Case 1: never resolves -> kill invoked once, returns false within bounded time.
        let mut stuck = FakeChild {
            mode: Mode::NeverResolves,
            kills: 0,
        };
        let t0 = tokio::time::Instant::now();
        let exited =
            wait_for_child_exit_bounded(&mut stuck, STOP_GRACEFUL_TIMEOUT, STOP_KILL_TIMEOUT).await;
        let elapsed = t0.elapsed();
        assert!(!exited, "unresponsive child must return false");
        assert_eq!(stuck.kills, 1, "force_kill must be invoked exactly once");
        assert!(
            elapsed >= STOP_GRACEFUL_TIMEOUT + STOP_KILL_TIMEOUT
                && elapsed
                    < STOP_GRACEFUL_TIMEOUT + STOP_KILL_TIMEOUT + std::time::Duration::from_secs(1),
            "bounded wait should complete right after graceful + kill timeouts, got {elapsed:?}"
        );

        // Case 2: graceful exit before deadline -> returns true, no force_kill.
        let mut timely = FakeChild {
            mode: Mode::GracefulIn(std::time::Duration::from_secs(1)),
            kills: 0,
        };
        assert!(
            wait_for_child_exit_bounded(&mut timely, STOP_GRACEFUL_TIMEOUT, STOP_KILL_TIMEOUT)
                .await
        );
        assert_eq!(timely.kills, 0, "timely exit must not call force_kill");

        // Case 3: exits after force_kill -> returns true.
        let mut after_kill = FakeChild {
            mode: Mode::ExitsAfterKillIn(std::time::Duration::from_secs(1)),
            kills: 0,
        };
        assert!(
            wait_for_child_exit_bounded(&mut after_kill, STOP_GRACEFUL_TIMEOUT, STOP_KILL_TIMEOUT)
                .await
        );
        assert_eq!(after_kill.kills, 1);
    }

    /// CodeRabbit #1685 (7AOzGE): a pending stop keeps ownership of its id.
    /// A second stop for the same id is refused and the entry stays in ACTIVE;
    /// a clean stop clears both ACTIVE and STOPPING.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_ownership_blocks_concurrent_stop_and_clears_on_success() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-stop-ownership";
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id().unwrap_or(0);
        {
            let mut active = ACTIVE.lock().await;
            active.insert(
                id.to_string(),
                ActiveMount {
                    child: MountChild::Process(Box::new(child)),
                    pid,
                    started_at: String::new(),
                    mountpoint: String::new(),
                    mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                    share_reader: None,
                },
            );
        }
        // Simulate another stop in progress for the same id.
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string());

        let err = stop_mount(id)
            .await
            .expect_err("concurrent stop must be refused");
        assert!(err.contains("already stopping"), "{err}");
        assert!(
            ACTIVE.lock().await.contains_key(id),
            "the entry must stay tracked while a stop owns the id"
        );

        // The owning stop finishes: the id leaves STOPPING and a clean stop
        // clears ACTIVE too.
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        stop_mount(id).await.expect("clean stop");
        assert!(!ACTIVE.lock().await.contains_key(id));
        assert!(!STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(id));
    }

    /// CodeRabbit #1685 (7AOzGG): deleting a mount that is not running removes
    /// its saved configuration; the command path is `stop_and_delete_config`.
    /// The mountpoint comes from `test_mount`, so the test also runs on
    /// Windows, where `validate_mountpoint` requires a drive letter.
    #[tokio::test]
    async fn stop_and_delete_removes_config_when_mount_not_running() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("mounts.json");
        let cfg = test_mount("t-del", dir.path());
        upsert_config_at(cfg, false, &sidecar, None).unwrap();
        assert!(load_registry_strict_at(&sidecar, None)
            .unwrap()
            .mounts
            .iter()
            .any(|m| m.id == "t-del"));
        stop_and_delete_config_at("t-del", &sidecar, None)
            .await
            .expect("not-running stop must allow deletion");
        assert!(
            !load_registry_strict_at(&sidecar, None)
                .unwrap()
                .mounts
                .iter()
                .any(|m| m.id == "t-del"),
            "config must be gone after delete of a stopped mount"
        );
    }

    /// CodeRabbit on #1685: a teardown failure whose error text contains the
    /// id (even an id that itself contains "is not running") is classified
    /// structurally, never by substring, so `stop_and_delete_config` keeps the
    /// configuration and stays retryable.
    #[tokio::test]
    async fn failed_teardown_keeps_config_even_when_error_text_contains_not_running() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("mounts.json");
        // An id that would fool a substring match on "is not running".
        let id = "backup is not running";
        let cfg = test_mount(id, dir.path());
        upsert_config_at(cfg, false, &sidecar, None).unwrap();

        TEST_STOP_OUTCOME
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                StopOutcome::Failed(format!("Mount '{id}' did not exit in time; retry unmount")),
            );
        let err = stop_and_delete_config_at(id, &sidecar, None)
            .await
            .expect_err("a failed teardown must not delete the config");
        assert!(err.contains("did not exit in time"), "{err}");
        assert!(
            load_registry_strict_at(&sidecar, None)
                .unwrap()
                .mounts
                .iter()
                .any(|m| m.id == id),
            "config must survive a failed teardown"
        );

        // Retryable: once the mount is really not running, deletion succeeds.
        stop_and_delete_config_at(id, &sidecar, None)
            .await
            .expect("retry after the child is gone must delete the config");
        assert!(
            !load_registry_strict_at(&sidecar, None)
                .unwrap()
                .mounts
                .iter()
                .any(|m| m.id == id),
            "config must be gone after a successful retry"
        );
    }

    /// CodeRabbit #1685 (7AUFnU): pause a REAL `stop_mount` after it removes
    /// the entry from `ACTIVE` and claims `STOPPING`, request concurrent
    /// `stop_and_delete_config_at`, then let the first stop's teardown fail.
    /// The concurrent delete must be refused (`already stopping`), the child
    /// must be restored into `ACTIVE`, and the configuration must remain on
    /// disk so a later retry can stop and delete it cleanly.
    #[tokio::test]
    async fn stop_and_delete_during_pending_stop_keeps_config() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("mounts.json");
        let id = "t-pending-stop";
        let cfg = test_mount(id, dir.path());
        upsert_config_at(cfg, false, &sidecar, None).unwrap();

        #[cfg(unix)]
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let child = tokio::process::Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        let pid = child.id().unwrap_or(0);
        {
            let mut active = ACTIVE.lock().await;
            active.insert(
                id.to_string(),
                ActiveMount {
                    child: MountChild::Process(Box::new(child)),
                    pid,
                    started_at: String::new(),
                    mountpoint: String::new(),
                    mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                    share_reader: None,
                },
            );
        }

        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let resume = std::sync::Arc::new(tokio::sync::Notify::new());
        TEST_STOP_PAUSE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestStopPause {
                    entered: entered.clone(),
                    resume: resume.clone(),
                    force_teardown_failure: true,
                },
            );

        let first_stop = tokio::spawn(async move { stop_mount(id).await });
        entered.notified().await;

        // Mid-stop invariant: entry is out of ACTIVE, id is owned by STOPPING.
        assert!(
            !ACTIVE.lock().await.contains_key(id),
            "paused real stop must have removed the entry from ACTIVE"
        );
        assert!(
            STOPPING
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(id),
            "paused real stop must own id in STOPPING"
        );

        let del_err = stop_and_delete_config_at(id, &sidecar, None)
            .await
            .expect_err("a pending real stop must not read as not-running");
        assert!(del_err.contains("already stopping"), "{del_err}");

        // Release the paused stop and let teardown fail.
        resume.notify_one();
        let stop_err = first_stop
            .await
            .expect("stop task must not panic")
            .expect_err("teardown failure must return Err");
        assert!(stop_err.contains("did not exit in time"), "{stop_err}");

        // The entry is restored to ACTIVE, STOPPING is cleared, and the config
        // is preserved on disk so the mount stays listed and retryable.
        assert!(
            ACTIVE.lock().await.contains_key(id),
            "failed teardown must restore the still-running child to ACTIVE"
        );
        assert!(
            !STOPPING
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(id),
            "failed teardown must release STOPPING"
        );
        assert!(
            load_registry_strict_at(&sidecar, None)
                .unwrap()
                .mounts
                .iter()
                .any(|m| m.id == id),
            "config must survive a concurrent delete when teardown fails"
        );

        // Retry now stops the real child and deletes the saved config.
        stop_and_delete_config_at(id, &sidecar, None)
            .await
            .expect("retry after failed teardown must stop child and delete config");
        assert!(!ACTIVE.lock().await.contains_key(id));
        assert!(
            !load_registry_strict_at(&sidecar, None)
                .unwrap()
                .mounts
                .iter()
                .any(|m| m.id == id),
            "config must be removed once the retry stops the mount"
        );
    }

    #[test]
    fn registry_default_is_sidecar() {
        let r = MountRegistry::default();
        assert_eq!(r.storage_mode, StorageMode::Sidecar);
        assert!(r.mounts.is_empty());
    }

    /// A `mounts.json` that exists but does not parse is an error on the
    /// write path: the strict load reports it, so `upsert_config`,
    /// `delete_config` and `switch_storage_mode` propagate the error and
    /// never save an empty registry over the mounts they could not read.
    #[test]
    fn an_unparseable_registry_is_never_overwritten() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("mounts.json");
        let bytes = b"{ not json".as_slice();
        std::fs::write(&path, bytes).unwrap();

        let err = upsert_config_at(test_mount("m1", data.path()), false, &path, None).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        let err = delete_config_at("m1", &path, None).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        let err = switch_storage_mode_at(StorageMode::Sidecar, &path, None).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// The sidecar fixture of `tests/cli_aerocloud_strict.rs` is a valid
    /// registry (`storage_mode` is snake_case), so a parse failure there can
    /// never stand in for the preservation the test checks.
    #[test]
    fn the_cli_test_sidecar_fixture_is_a_valid_registry() {
        let fixture = include_str!("../tests/cli_aerocloud_strict.rs")
            .lines()
            .find(|l| l.contains("storage_mode") && l.contains("mounts"))
            .and_then(|l| l.split("b\"").nth(1))
            .and_then(|l| l.split("\".to_vec()").next())
            .expect("fixture line")
            .replace("\\\"", "\"");
        let registry: MountRegistry = serde_json::from_str(&fixture).unwrap();
        assert_eq!(registry.storage_mode, StorageMode::Sidecar);
    }

    /// An absent `mounts.json` still loads as the default registry, so the
    /// mutators keep their default-plus-save path.
    #[test]
    fn an_absent_registry_loads_as_default() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("mounts.json");
        let registry = load_from_sidecar_strict_at(&path).unwrap();
        assert_eq!(registry.storage_mode, StorageMode::Sidecar);
        assert!(registry.mounts.is_empty());
    }

    /// A metadata error on `mounts.json` (unreadable parent directory) is an
    /// error, not a missing file: `exists()` would report false here.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_registry_dir_is_an_error_not_a_default() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the read, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the read, skipping");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("cfg");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("mounts.json");
        let bytes = b"{ \"mounts\": [] }".as_slice();
        std::fs::write(&path, bytes).unwrap();
        struct PermGuard(std::path::PathBuf);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _guard = PermGuard(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = load_from_sidecar_strict_at(&path).unwrap_err();
        assert!(err.contains("read failed"), "{err}");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// Only `CredentialError::NotFound` means an empty vault registry; every
    /// other vault error is an error, so a mutator cannot mistake an
    /// unreadable vault for an empty one.
    #[test]
    fn vault_registry_distinguishes_not_found_from_real_errors() {
        let empty = vault_registry_from_get(Err(CredentialError::NotFound(
            VAULT_REGISTRY_KEY.to_string(),
        )))
        .unwrap();
        assert_eq!(empty.storage_mode, StorageMode::Vault);
        assert!(empty.mounts.is_empty());
        for err in [
            CredentialError::Encryption("bad".to_string()),
            CredentialError::Serialization("bad".to_string()),
            CredentialError::InvalidKeyFile,
        ] {
            assert!(vault_registry_from_get(Err(err)).is_err());
        }
        let good = serde_json::to_string(&MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: vec![MountConfig {
                id: "m1".into(),
                name: String::new(),
                profile: "p".into(),
                remote_path: String::new(),
                mountpoint: String::new(),
                read_only: false,
                cache_ttl: 0,
                allow_other: false,
                auto_start: false,
                created_at: String::new(),
                account: None,
            }],
        })
        .unwrap();
        let parsed = vault_registry_from_get(Ok(good)).unwrap();
        assert_eq!(parsed.mounts.len(), 1);
        assert!(vault_registry_from_get(Ok("{ not json".to_string())).is_err());
    }

    /// A parse error names the kind and position, never the value, on every
    /// registry read: sidecar, strict vault and the reader's vault path.
    #[test]
    fn a_registry_parse_error_does_not_quote_the_values() {
        let bad = r#"{"storage_mode": "sidecar", "mounts": "SENTINEL-SECRET"}"#;
        let data = tempfile::tempdir().unwrap();
        let sidecar = data.path().join("mounts.json");
        std::fs::write(&sidecar, bad).unwrap();
        let vault_dir = tempfile::tempdir().unwrap();
        let store = test_vault(vault_dir.path(), 11);
        store.store(VAULT_REGISTRY_KEY, bad).unwrap();
        for err in [
            load_from_sidecar_strict_at(&sidecar).unwrap_err(),
            vault_registry_from_get(Ok(bad.to_string())).unwrap_err(),
            load_from_vault_with(Some(&store)).unwrap_err(),
        ] {
            assert!(err.contains("parse"), "{err}");
            assert!(!err.contains("SENTINEL-SECRET"), "{err}");
        }
    }

    /// A vault database that does not parse fails the strict registry read
    /// with the kind and position, never a value quoted from the file.
    #[test]
    fn a_corrupt_vault_database_error_does_not_quote_its_values() {
        let vault_dir = tempfile::tempdir().unwrap();
        let store = test_vault(vault_dir.path(), 13);
        std::fs::write(
            vault_dir.path().join("vault.db"),
            r#"{"entries": "SENTINEL-SECRET"}"#,
        )
        .unwrap();
        let err = registry_from_vault_store(&store).unwrap_err();
        assert!(!err.contains("SENTINEL-SECRET"), "{err}");
    }

    /// A vault payload is in Vault mode whatever it says: an omitted mode
    /// (the Sidecar default) or an explicit Sidecar would route the next save
    /// to the plaintext sidecar.
    #[test]
    fn a_vault_registry_is_always_in_vault_mode() {
        let vault_dir = tempfile::tempdir().unwrap();
        let store = test_vault(vault_dir.path(), 17);
        for payload in [
            r#"{"mounts": []}"#,
            r#"{"storage_mode": "sidecar", "mounts": []}"#,
        ] {
            let parsed = vault_registry_from_get(Ok(payload.to_string())).unwrap();
            assert_eq!(parsed.storage_mode, StorageMode::Vault, "{payload}");
            store.store(VAULT_REGISTRY_KEY, payload).unwrap();
            let read = load_from_vault_with(Some(&store)).unwrap();
            assert_eq!(read.storage_mode, StorageMode::Vault, "{payload}");
        }
    }

    fn test_vault(dir: &Path, key: u8) -> CredentialStore {
        let path = dir.join("vault.db");
        CredentialStore::write_test_vault(&path, &[key; 32]);
        CredentialStore::from_verified_key(&path, &[key; 32])
    }

    /// A mount that passes `upsert_config` validation on every platform: a
    /// drive letter on Windows, an absolute path elsewhere.
    fn test_mount(id: &str, dir: &Path) -> MountConfig {
        let mountpoint = if cfg!(windows) {
            "Z:".to_string()
        } else {
            dir.join("mnt").to_string_lossy().into_owned()
        };
        MountConfig {
            id: id.into(),
            name: String::new(),
            profile: "p".into(),
            remote_path: String::new(),
            mountpoint,
            read_only: false,
            cache_ttl: 0,
            allow_other: false,
            auto_start: false,
            created_at: String::new(),
            account: None,
        }
    }

    /// An unreadable vault registry plus a valid Vault-mode sidecar stub:
    /// mutation (`upsert_config`, `delete_config`) and migration
    /// (`switch_storage_mode`) must error and leave BOTH stores untouched,
    /// against a real test vault. Before the fix the strict loader fell back
    /// to the empty stub: the upsert saved one mount over the vault registry,
    /// and the switch saved an empty sidecar and deleted the vault entry.
    #[test]
    fn an_unreadable_vault_registry_preserves_both_stores() {
        let vault_dir = tempfile::tempdir().unwrap();
        let store = test_vault(vault_dir.path(), 7);
        store.store(VAULT_REGISTRY_KEY, "{ not json").unwrap();

        let data = tempfile::tempdir().unwrap();
        let sidecar = data.path().join("mounts.json");
        let stub = MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: Vec::new(),
        };
        save_to_sidecar_at(&stub, &sidecar).unwrap();
        let sidecar_before = std::fs::read(&sidecar).unwrap();
        let untouched = || {
            assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_before);
            assert_eq!(store.get(VAULT_REGISTRY_KEY).unwrap(), "{ not json");
        };

        let mount = test_mount("m1", data.path());
        let err = upsert_config_at(mount, false, &sidecar, Some(&store)).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        untouched();

        let err = delete_config_at("m1", &sidecar, Some(&store)).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        untouched();

        let err = switch_storage_mode_at(StorageMode::Sidecar, &sidecar, Some(&store)).unwrap_err();
        assert!(err.contains("parse"), "{err}");
        untouched();

        // A locked vault is an error too, never the stub's empty list.
        let err = switch_storage_mode_at(StorageMode::Sidecar, &sidecar, None).unwrap_err();
        assert!(err.contains("locked"), "{err}");
        untouched();
    }

    /// A corrupt `vault.db` (not a corrupt registry value) is an error for
    /// the mutators too: `CredentialStore::get` reports the database parse
    /// failure instead of a missing key, so the strict load cannot read it
    /// as an empty registry. Both files keep their bytes.
    #[test]
    fn a_corrupt_vault_database_preserves_both_stores() {
        let vault_dir = tempfile::tempdir().unwrap();
        let store = test_vault(vault_dir.path(), 7);
        let data = tempfile::tempdir().unwrap();
        let sidecar = data.path().join("mounts.json");
        save_to_vault_with(
            &store,
            &MountRegistry {
                storage_mode: StorageMode::Vault,
                mounts: vec![test_mount("m0", data.path())],
            },
            &sidecar,
        )
        .unwrap();
        let vault_db = vault_dir.path().join("vault.db");
        std::fs::write(&vault_db, b"{ not a vault").unwrap();
        let vault_before = std::fs::read(&vault_db).unwrap();
        let sidecar_before = std::fs::read(&sidecar).unwrap();
        let untouched = || {
            assert_eq!(std::fs::read(&vault_db).unwrap(), vault_before);
            assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_before);
        };

        let err = upsert_config_at(test_mount("m1", data.path()), false, &sidecar, Some(&store))
            .unwrap_err();
        assert!(err.contains("vault read"), "{err}");
        untouched();

        let err = delete_config_at("m0", &sidecar, Some(&store)).unwrap_err();
        assert!(err.contains("vault read"), "{err}");
        untouched();

        let err = switch_storage_mode_at(StorageMode::Sidecar, &sidecar, Some(&store)).unwrap_err();
        assert!(err.contains("vault read"), "{err}");
        untouched();
    }

    /// The same seams on a readable vault: the mount survives the migration
    /// to the sidecar, and the vault entry is cleared. Without this, the
    /// preservation test above would also pass on a mutator that never
    /// writes anything.
    #[test]
    fn a_readable_vault_registry_migrates_to_the_sidecar() {
        let vault_dir = tempfile::tempdir().unwrap();
        let store = test_vault(vault_dir.path(), 7);
        let data = tempfile::tempdir().unwrap();
        let sidecar = data.path().join("mounts.json");
        save_to_vault_with(
            &store,
            &MountRegistry {
                storage_mode: StorageMode::Vault,
                mounts: Vec::new(),
            },
            &sidecar,
        )
        .unwrap();

        upsert_config_at(test_mount("m1", data.path()), false, &sidecar, Some(&store)).unwrap();
        let in_vault = registry_from_vault_store(&store).unwrap();
        assert_eq!(in_vault.mounts.len(), 1);

        switch_storage_mode_at(StorageMode::Sidecar, &sidecar, Some(&store)).unwrap();
        let migrated = load_from_sidecar_strict_at(&sidecar).unwrap();
        assert_eq!(migrated.storage_mode, StorageMode::Sidecar);
        assert_eq!(migrated.mounts.len(), 1);
        assert_eq!(migrated.mounts[0].id, "m1");
        assert!(matches!(
            store.get(VAULT_REGISTRY_KEY),
            Err(CredentialError::NotFound(_))
        ));
    }

    /// A failed sidecar stub write surfaces as an error (the `?` in
    /// `save_to_vault_with`), against a real test vault: an unwritable
    /// sidecar directory makes the stub write fail and the caller sees it.
    #[cfg(unix)]
    #[test]
    fn a_failed_stub_write_is_an_error_not_swallowed() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the write, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the write, skipping");
            return;
        }
        let vault_dir = tempfile::tempdir().unwrap();
        let vault_path = vault_dir.path().join("vault.db");
        CredentialStore::write_test_vault(&vault_path, &[7u8; 32]);
        let store = CredentialStore::from_verified_key(&vault_path, &[7u8; 32]);
        let registry = MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: vec![MountConfig {
                id: "m1".into(),
                name: String::new(),
                profile: "p".into(),
                remote_path: String::new(),
                mountpoint: String::new(),
                read_only: false,
                cache_ttl: 0,
                allow_other: false,
                auto_start: false,
                created_at: String::new(),
                account: None,
            }],
        };
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("cfg");
        std::fs::create_dir(&dir).unwrap();
        struct PermGuard(std::path::PathBuf);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _guard = PermGuard(dir.clone());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let sidecar = dir.join("mounts.json");
        assert!(save_to_vault_with(&store, &registry, &sidecar).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!sidecar.exists());
        // No entry existed before, so the rollback removes the one just written.
        assert!(matches!(
            store.get(VAULT_REGISTRY_KEY),
            Err(CredentialError::NotFound(_))
        ));
    }

    /// A read that starts while a vault save is between its store and a
    /// failing stub write waits for the rollback and returns the registry
    /// that stays saved, never the value about to be undone: `start_mount`
    /// would otherwise mount a folder the saved configuration never holds.
    #[cfg(unix)]
    #[test]
    fn a_read_during_a_failed_vault_save_sees_the_registry_that_stays() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        // SAFETY: libc::geteuid() has no arguments or preconditions; as root chmod cannot block the write, so the test skips itself here.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root: chmod cannot block the write, skipping");
            return;
        }
        let vault_dir = tempfile::tempdir().unwrap();
        let vault_path = vault_dir.path().join("vault.db");
        CredentialStore::write_test_vault(&vault_path, &[7u8; 32]);
        let store = CredentialStore::from_verified_key(&vault_path, &[7u8; 32]);
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("cfg");
        std::fs::create_dir(&dir).unwrap();
        let sidecar = dir.join("mounts.json");
        let mut mount = test_mount("m1", data.path());
        mount.remote_path = "/old".into();
        save_to_vault_with(
            &store,
            &MountRegistry {
                storage_mode: StorageMode::Vault,
                mounts: vec![mount.clone()],
            },
            &sidecar,
        )
        .unwrap();
        struct PermGuard(std::path::PathBuf);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _guard = PermGuard(dir.clone());
        // The stub stays readable, so the read finds the vault; a new stub
        // cannot be written next to it.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let read_in_window = Arc::new(AtomicBool::new(false));
        let reader = Arc::new(Mutex::new(None));
        {
            let read_in_window = read_in_window.clone();
            let reader = reader.clone();
            let vault_path = vault_path.clone();
            let sidecar = sidecar.clone();
            *BEFORE_STUB_WRITE.lock().unwrap() = Some((
                sidecar.clone(),
                Box::new(move || {
                    let handle = std::thread::spawn(move || {
                        let store = CredentialStore::from_verified_key(&vault_path, &[7u8; 32]);
                        load_registry_at(&sidecar, Some(&store))
                            .mounts
                            .first()
                            .map(|m| m.remote_path.clone())
                    });
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    read_in_window.store(handle.is_finished(), Ordering::SeqCst);
                    *reader.lock().unwrap() = Some(handle);
                }),
            ));
        }
        let mut changed = mount;
        changed.remote_path = "/new".into();
        assert!(upsert_config_at(changed, false, &sidecar, Some(&store)).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            !read_in_window.load(Ordering::SeqCst),
            "the read ran inside the save's window"
        );
        let handle = reader
            .lock()
            .unwrap()
            .take()
            .expect("the save reached its stub write");
        assert_eq!(handle.join().unwrap().as_deref(), Some("/old"));
    }

    /// The happy path of the same seam: vault entry written, stub records
    /// Vault mode with no mounts.
    #[test]
    fn a_vault_save_writes_the_registry_and_the_mode_stub() {
        let vault_dir = tempfile::tempdir().unwrap();
        let vault_path = vault_dir.path().join("vault.db");
        CredentialStore::write_test_vault(&vault_path, &[7u8; 32]);
        let store = CredentialStore::from_verified_key(&vault_path, &[7u8; 32]);
        let registry = MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: Vec::new(),
        };
        let data = tempfile::tempdir().unwrap();
        let sidecar = data.path().join("mounts.json");
        save_to_vault_with(&store, &registry, &sidecar).unwrap();
        let stub: MountRegistry =
            serde_json::from_str(&std::fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(stub.storage_mode, StorageMode::Vault);
        assert!(stub.mounts.is_empty());
        let roundtrip = registry_from_vault_store(&store).unwrap();
        assert_eq!(roundtrip.storage_mode, StorageMode::Vault);
    }

    /// A failed sidecar stub write must roll the vault entry back: the
    /// caller gets an error AND the vault keeps its previous bytes, so a
    /// retried upsert cannot duplicate the mount. `mounts.tmp` created as a
    /// directory makes `fs::write` fail on every platform, root included.
    #[test]
    fn a_failed_stub_write_rolls_back_the_vault_entry() {
        let vault_dir = tempfile::tempdir().unwrap();
        let vault_path = vault_dir.path().join("vault.db");
        CredentialStore::write_test_vault(&vault_path, &[7u8; 32]);
        let store = CredentialStore::from_verified_key(&vault_path, &[7u8; 32]);
        let registry = MountRegistry {
            storage_mode: StorageMode::Vault,
            mounts: vec![MountConfig {
                id: "m0".into(),
                name: String::new(),
                profile: "p0".into(),
                remote_path: String::new(),
                mountpoint: String::new(),
                read_only: false,
                cache_ttl: 0,
                allow_other: false,
                auto_start: false,
                created_at: String::new(),
                account: None,
            }],
        };
        let data = tempfile::tempdir().unwrap();
        let sidecar = data.path().join("mounts.json");
        save_to_vault_with(&store, &registry, &sidecar).unwrap();
        let before = store.get(VAULT_REGISTRY_KEY).unwrap();

        // Break the stub write: mounts.tmp exists as a directory.
        std::fs::create_dir(sidecar.with_extension("tmp")).unwrap();
        let mut config = MountConfig {
            profile: "p1".into(),
            ..test_mount("", data.path())
        };
        let err = upsert_config_at(config.clone(), false, &sidecar, Some(&store)).unwrap_err();
        assert!(err.contains("Mount registry write"), "{err}");
        // The vault entry is byte-identical: nothing was committed.
        assert_eq!(store.get(VAULT_REGISTRY_KEY).unwrap(), before);

        // Retry after removing the obstacle: exactly m0 + the new mount.
        std::fs::remove_dir(sidecar.with_extension("tmp")).unwrap();
        config.id = String::new();
        upsert_config_at(config, false, &sidecar, Some(&store)).unwrap();
        let after = registry_from_vault_store(&store).unwrap();
        assert_eq!(after.mounts.len(), 2, "{:?}", after.mounts);
        assert!(after.mounts.iter().any(|m| m.id == "m0"));
    }

    /// A registry read waits for a mutation in progress: the production
    /// reader runs under the write lock, so it never sees a vault value a
    /// failed stub write is about to roll back.
    #[test]
    fn a_registry_read_waits_for_a_mutation_in_progress() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let data = tempfile::tempdir().unwrap();
        let sidecar = data.path().join("mounts.json");
        save_to_sidecar_at(
            &MountRegistry {
                storage_mode: StorageMode::Sidecar,
                mounts: vec![test_mount("m1", data.path())],
            },
            &sidecar,
        )
        .unwrap();
        let guard = MOUNT_REGISTRY_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let done = done.clone();
            let sidecar = sidecar.clone();
            std::thread::spawn(move || {
                let registry = load_registry_at(&sidecar, None);
                done.store(true, Ordering::SeqCst);
                registry
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !done.load(Ordering::SeqCst),
            "the read ran while a mutation held the lock"
        );
        drop(guard);
        let registry = reader.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(registry.mounts.len(), 1);
    }

    /// Concurrent upserts on the same sidecar must lose no mount: the
    /// write lock serializes load-mutate-save. 20 rounds; without the lock
    /// this goes red (lost updates or tmp-file races) in some rounds.
    #[test]
    fn concurrent_upserts_lose_no_mount() {
        const THREADS: usize = 16;
        const ROUNDS: usize = 20;
        for round in 0..ROUNDS {
            let data = tempfile::tempdir().unwrap();
            let sidecar = data.path().join("mounts.json");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
            let mut handles = Vec::new();
            for i in 0..THREADS {
                let sidecar = sidecar.clone();
                let dir = data.path().to_path_buf();
                let barrier = barrier.clone();
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    let config = MountConfig {
                        profile: format!("p{i}"),
                        ..test_mount(&format!("m{i}"), &dir)
                    };
                    upsert_config_at(config, false, &sidecar, None)
                }));
            }
            for handle in handles {
                handle.join().unwrap().unwrap_or_else(|e| {
                    panic!("round {round}: upsert failed: {e}");
                });
            }
            let registry = load_from_sidecar_strict_at(&sidecar).unwrap();
            assert_eq!(
                registry.mounts.len(),
                THREADS,
                "round {round}: lost upserts: {:?}",
                registry.mounts.iter().map(|m| &m.id).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn validate_no_shell_specials_accepts_normal_input() {
        assert!(validate_no_shell_specials("Profile name", "MyServer").is_ok());
        assert!(validate_no_shell_specials("Profile name", "My Server (prod)").is_ok());
        assert!(validate_no_shell_specials("Remote path", "/srv/data/2026-05").is_ok());
        assert!(validate_no_shell_specials("Remote path", "/home/user.with.dots/_a-b").is_ok());
    }

    #[test]
    fn validate_no_shell_specials_rejects_quote_injection() {
        let payload = "abc\"; powershell -e <b64>; \"";
        let err = validate_no_shell_specials("Profile name", payload).unwrap_err();
        assert!(err.contains("Profile name"));
        assert!(err.contains("shell-metacharacters"));
    }

    #[test]
    fn validate_no_shell_specials_rejects_each_metachar() {
        for ch in ['"', ';', '&', '|', '\n', '\r', '\0', '`', '$'] {
            let payload = format!("ok{}tail", ch);
            assert!(
                validate_no_shell_specials("X", &payload).is_err(),
                "char {:?} must be rejected",
                ch
            );
        }
    }

    #[test]
    fn validate_no_shell_specials_accepts_unicode() {
        assert!(validate_no_shell_specials("Profile name", "Nas \u{00E9}t\u{00E9}").is_ok());
    }

    /// CodeRabbit #1685 (7AWzYH): recheck the credential vault AFTER mount
    /// teardown completes. If Lock Now or a relock happens while waiting for
    /// the child to exit, deletion must fail and leave the vault-backed mount
    /// configuration intact; without locking, deletion succeeds.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_and_delete_rechecks_vault_after_teardown() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::Arc;

        for scenario in ["locked", "relocked", "unlocked"] {
            let data = tempfile::tempdir().unwrap();
            let sidecar = data.path().join("mounts.json");
            let vault_path = data.path().join("vault.db");
            let key = [0x42u8; 32];
            CredentialStore::write_test_vault(&vault_path, &key);
            let store = CredentialStore::from_verified_key(&vault_path, &key);
            let id = format!("t-vault-recheck-{scenario}");
            let cfg = test_mount(&id, data.path());
            let initial_registry = MountRegistry {
                storage_mode: StorageMode::Vault,
                mounts: vec![cfg],
            };
            save_to_vault_with(&store, &initial_registry, &sidecar).unwrap();

            let child = tokio::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let pid = child.id().unwrap_or(0);
            {
                let mut active = ACTIVE.lock().await;
                active.insert(
                    id.clone(),
                    ActiveMount {
                        child: MountChild::Process(Box::new(child)),
                        pid,
                        started_at: String::new(),
                        mountpoint: String::new(),
                        mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                        share_reader: None,
                    },
                );
            }

            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            TEST_STOP_PAUSE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(
                    id.clone(),
                    TestStopPause {
                        entered: entered.clone(),
                        resume: resume.clone(),
                        force_teardown_failure: false,
                    },
                );

            let vault_unlocked = Arc::new(AtomicBool::new(true));
            let vault_gen = Arc::new(AtomicU64::new(10));
            let unlocked_for_task = vault_unlocked.clone();
            let gen_for_task = vault_gen.clone();
            let sidecar_for_task = sidecar.clone();
            let vault_path_for_task = vault_path.clone();
            let id_for_task = id.clone();

            let del_task = tokio::spawn(async move {
                stop_and_delete_config_with(
                    &id_for_task,
                    &sidecar_for_task,
                    Some(10),
                    move || {
                        let s = if unlocked_for_task.load(Ordering::SeqCst) {
                            Some(CredentialStore::from_verified_key(
                                &vault_path_for_task,
                                &key,
                            ))
                        } else {
                            None
                        };
                        (s, gen_for_task.load(Ordering::SeqCst))
                    },
                    false,
                )
                .await
            });

            // Pause mid-teardown and apply the vault state change.
            entered.notified().await;
            match scenario {
                "locked" => {
                    vault_unlocked.store(false, Ordering::SeqCst);
                    vault_gen.fetch_add(1, Ordering::SeqCst);
                }
                "relocked" => {
                    vault_gen.fetch_add(2, Ordering::SeqCst);
                }
                _ => {}
            }
            resume.notify_one();

            let res = del_task.await.unwrap();
            let remaining = registry_from_vault_store(&store).unwrap();
            match scenario {
                "locked" => {
                    let err = res.expect_err("locked vault must refuse delete");
                    assert!(err.contains("Vault is locked"), "{err}");
                    assert!(
                        remaining.mounts.iter().any(|m| m.id == id),
                        "config must stay intact when vault locked during teardown"
                    );
                }
                "relocked" => {
                    let err = res.expect_err("relocked vault must refuse delete");
                    assert!(err.contains("Vault lock state changed"), "{err}");
                    assert!(
                        remaining.mounts.iter().any(|m| m.id == id),
                        "config must stay intact when vault relocked during teardown"
                    );
                }
                _ => {
                    res.expect("unlocked unchanged vault must allow deletion");
                    assert!(
                        !remaining.mounts.iter().any(|m| m.id == id),
                        "config must be deleted when vault stayed unlocked"
                    );
                }
            }
        }
    }

    /// CodeRabbit #1685 (7AW0GW): publish_active_mount must re-check both
    /// ACTIVE and STOPPING under the ACTIVE lock so overlapping starts cannot
    /// publish a duplicate or overwrite a pending stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn publish_active_mount_refuses_duplicate_when_active_or_stopping() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-publish-dup-check";
        let spawn_sleeper = || {
            let mut cmd = tokio::process::Command::new("sleep");
            cmd.arg("30").kill_on_drop(true);
            let child = cmd.spawn().unwrap();
            let pid = child.id().unwrap_or(0);
            ActiveMount {
                child: MountChild::Process(Box::new(child)),
                pid,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            }
        };

        let reserve = || StartingMountGuard::reserve(id, "DupMount", &crate::EXITING, None);

        // A runtime check at publication must catch a stop or an active
        // entry even if the earlier reservation passed.
        let reservation = reserve().await.unwrap();
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string());
        let err = publish_active_mount_with_exiting_and_rev(
            reservation,
            "DupMount",
            spawn_sleeper(),
            &crate::EXITING,
            None,
        )
        .await
        .expect_err("must refuse publish while STOPPING owns id");
        assert!(err.contains("is stopping"), "{err}");
        assert!(!ACTIVE.lock().await.contains_key(id));
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);

        let reservation = reserve().await.unwrap();
        ACTIVE.lock().await.insert(id.to_string(), spawn_sleeper());
        let err = publish_active_mount_with_exiting_and_rev(
            reservation,
            "DupMount",
            spawn_sleeper(),
            &crate::EXITING,
            None,
        )
        .await
        .expect_err("must refuse duplicate publication while ACTIVE");
        assert!(err.contains("already running"), "{err}");

        // Cleanup the first child cleanly.
        stop_mount(id).await.expect("clean stop");
    }

    /// CodeRabbit #1685 (7AWzYM): Windows drive unmap fails closed when the
    /// drive letter remains mapped, and succeeds when unmap succeeds or the
    /// drive is already gone.
    #[test]
    fn windows_drive_unmap_keeps_config_retryable_on_failure() {
        assert_eq!(windows_drive_letter("z:"), Some("Z:".to_string()));
        assert_eq!(windows_drive_letter("Z:\\"), Some("Z:".to_string()));
        assert_eq!(windows_drive_letter("/tmp/mnt"), None);

        // Non-drive mountpoint is a no-op.
        assert!(unmap_windows_drive_with("/tmp/mnt", |_| Err("boom".into()), |_| true).is_ok());
        // Unmap succeeds.
        let mut called_with = String::new();
        assert!(unmap_windows_drive_with(
            "z",
            |drive| {
                called_with = drive.to_string();
                Ok(())
            },
            |_| true
        )
        .is_ok());
        assert_eq!(called_with, "Z:");
        // Unmap returns error, drive already unmapped -> Ok.
        assert!(unmap_windows_drive_with("Z:", |_| Err("not found".into()), |_| false).is_ok());
        // Unmap returns error while drive is STILL mapped -> Err (keeps config retryable).
        let err = unmap_windows_drive_with("Z:", |_| Err("access denied".into()), |_| true)
            .expect_err("must fail when drive stays mapped");
        assert!(err.contains("Z:") && err.contains("access denied"), "{err}");
    }

    /// CodeRabbit #1685 (outside-diff mount_manager.rs:958): stop_all must
    /// propagate teardown failures instead of discarding them, while keeping
    /// already-stopped mounts stopped and failed mounts tracked for retry.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_all_propagates_failure_keeps_stopped_mounts_stopped_and_stays_retryable() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id_fail = "t-stop-all-fail";
        let id_ok = "t-stop-all-ok";
        let spawn_sleeper = || {
            let mut cmd = tokio::process::Command::new("sleep");
            cmd.arg("30").kill_on_drop(true);
            let child = cmd.spawn().unwrap();
            let pid = child.id().unwrap_or(0);
            ActiveMount {
                child: MountChild::Process(Box::new(child)),
                pid,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            }
        };

        publish_active_mount(id_fail, "FailMount", spawn_sleeper())
            .await
            .unwrap();
        publish_active_mount(id_ok, "OkMount", spawn_sleeper())
            .await
            .unwrap();

        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let resume = std::sync::Arc::new(tokio::sync::Notify::new());
        resume.notify_one();
        TEST_STOP_PAUSE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id_fail.to_string(),
                TestStopPause {
                    entered,
                    resume,
                    force_teardown_failure: true,
                },
            );

        let failures = stop_all()
            .await
            .expect_err("stop_all must report teardown failure");
        assert!(
            failures.iter().any(|e| e.contains(id_fail)),
            "expected failure for {id_fail}, got: {failures:?}"
        );
        // The mount that succeeded stays stopped; the failed mount stays in ACTIVE.
        {
            let active = ACTIVE.lock().await;
            assert!(
                !active.contains_key(id_ok),
                "already-stopped mount must stay stopped"
            );
            assert!(
                active.contains_key(id_fail),
                "failed mount must stay tracked for retry"
            );
        }

        // Retry stop_all: now stops the remaining mount cleanly.
        stop_all().await.expect("retry stop_all should succeed");
        assert!(!ACTIVE.lock().await.contains_key(id_fail));
    }

    /// CodeRabbit #1685 (outside-diff mount_manager.rs:958): a mount already
    /// mid-teardown (moved out of `ACTIVE` and owned by `STOPPING`) must cause
    /// `stop_all()` to fail with `already stopping` instead of returning `Ok(())`
    /// and letting `exit_app` terminate mid-teardown.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_all_refuses_exit_while_mount_is_already_stopping() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-stop-all-in-stopping";
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30").kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let pid = child.id().unwrap_or(0);
        publish_active_mount(
            id,
            "InFlightStop",
            ActiveMount {
                child: MountChild::Process(Box::new(child)),
                pid,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
        )
        .await
        .unwrap();

        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let resume = std::sync::Arc::new(tokio::sync::Notify::new());
        TEST_STOP_PAUSE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestStopPause {
                    entered: entered.clone(),
                    resume: resume.clone(),
                    force_teardown_failure: false,
                },
            );

        let inflight = tokio::spawn(async move { stop_mount(id).await });
        entered.notified().await;
        assert!(!ACTIVE.lock().await.contains_key(id));
        assert!(STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(id));

        let errs = stop_all()
            .await
            .expect_err("stop_all must refuse while a mount is already in STOPPING");
        assert!(
            errs.iter()
                .any(|e| e.contains(id) && e.contains("already stopping")),
            "expected AlreadyStopping error for {id}, got: {errs:?}"
        );

        // Once the in-flight stop finishes, retrying stop_all succeeds.
        resume.notify_one();
        inflight.await.unwrap().expect("in-flight stop completes");
        stop_all()
            .await
            .expect("retry stop_all after teardown completes must succeed");
    }

    /// Greptile #1685 (7AXqT5 + 7AXqTx):
    /// 1) When Windows drive unmap fails after the child exits, the mount stays
    ///    tracked in `PENDING_UNMAP` so `stop_mount`, `stop_and_delete_config`,
    ///    and `stop_all` all retry the unmap until it succeeds.
    /// 2) Deleting an unrelated stopped mount (never in `PENDING_UNMAP`) never
    ///    attempts to unmap another drive assigned to that letter.
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_drive_unmap_stays_tracked_and_retries_through_stop_all() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("mounts.json");
        let id = "t-pending-unmap-retry";
        let stopped_id = "t-unrelated-stopped";
        upsert_config_at(test_mount(id, dir.path()), false, &sidecar, None).unwrap();
        upsert_config_at(test_mount(stopped_id, dir.path()), false, &sidecar, None).unwrap();

        // 1) Deleting an unrelated stopped mount must never run unmap even if
        // TEST_UNMAP_FAIL would fail for its id (7AXqTx).
        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(stopped_id.to_string(), true);
        stop_and_delete_config_at(stopped_id, &sidecar, None)
            .await
            .expect("unrelated stopped mount must delete without touching any drive mapping");
        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(stopped_id);

        // 2) Active mount stops its child, but drive unmap fails -> stays
        // tracked in PENDING_UNMAP, blocks delete and stop_all until retry succeeds (7AXqT5).
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30").kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let pid = child.id().unwrap_or(0);
        publish_active_mount(
            id,
            "WinDriveMount",
            ActiveMount {
                child: MountChild::Process(Box::new(child)),
                pid,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
        )
        .await
        .unwrap();

        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string(), true);

        let err = stop_mount(id)
            .await
            .expect_err("failed drive unmap must return Err");
        assert!(err.contains("Z:"), "{err}");
        assert!(
            PENDING_UNMAP
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(id),
            "failed drive unmap must stay tracked in PENDING_UNMAP"
        );

        // Deleting while unmap still fails must keep the saved config.
        let del_err = stop_and_delete_config_at(id, &sidecar, None)
            .await
            .expect_err("delete must refuse while drive unmap still fails");
        assert!(del_err.contains("Z:"), "{del_err}");
        assert!(load_registry_at(&sidecar, None)
            .mounts
            .iter()
            .any(|m| m.id == id));

        // stop_all must ALSO see the pending unmap and fail while unmap fails.
        let all_errs = stop_all()
            .await
            .expect_err("stop_all must retry pending drive cleanup and fail while unmap fails");
        assert!(all_errs.iter().any(|e| e.contains("Z:")), "{all_errs:?}");

        // Once unmap succeeds, retrying stop_all clears PENDING_UNMAP cleanly.
        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string(), false);
        stop_all()
            .await
            .expect("retry stop_all must succeed once drive unmap succeeds");
        assert!(!PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id));
        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);

        // Now deleting the config succeeds.
        stop_and_delete_config_at(id, &sidecar, None)
            .await
            .expect("delete succeeds after drive cleanup completed");
    }

    /// A mount on `Z:` that reported its share, for the question the Windows
    /// update asks before it starts an installer.
    fn mounted_letter(child: MountChild) -> ActiveMount {
        ActiveMount {
            child,
            pid: 0,
            started_at: String::new(),
            mountpoint: "Z:".to_string(),
            mapped_share: std::sync::Arc::new(std::sync::Mutex::new(Some(
                "http://127.0.0.1:52222".to_string(),
            ))),
            share_reader: None,
        }
    }

    /// Whether Windows still shows the letter of [`mounted_letter`].
    fn set_letter(id: &str, connected: bool) {
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestUnmapBehavior {
                    current_target: connected.then(|| r"\\127.0.0.1@52222\DavWWWRoot".to_string()),
                    query_calls: Default::default(),
                },
            );
    }

    #[tokio::test]
    async fn a_starting_mount_counts_as_a_mounted_drive() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        assert!(!has_mounted_drives().await, "setup: no mount left behind");
        let starting = StartingMountGuard::reserve("t-drive-starts", "D", &crate::EXITING, None)
            .await
            .expect("setup: reserve the start");
        let mounted = has_mounted_drives().await;
        drop(starting);
        assert!(mounted, "its process is about to start");
    }

    #[tokio::test]
    async fn a_stopping_mount_counts_as_a_mounted_drive() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        assert!(!has_mounted_drives().await, "setup: no mount left behind");
        let id = "t-drive-stops";
        STOPPING.lock().unwrap().insert(id.to_string());
        let mounted = has_mounted_drives().await;
        STOPPING.lock().unwrap().remove(id);
        assert!(mounted, "its process has not ended yet");
    }

    #[tokio::test]
    async fn asking_for_mounted_drives_stops_none() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-drive-stays";
        let kills = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let child = MountChild::NeverResolves(kills.clone());
        publish_active_mount(id, "D", mounted_letter(child))
            .await
            .expect("setup: publish");
        let mounted = has_mounted_drives().await;
        let kept = ACTIVE.lock().await.remove(id).is_some();
        assert_eq!(
            kills.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "its process was not told to end"
        );
        assert!(mounted && kept, "mounted {mounted}, kept {kept}");
    }

    /// While one letter is looked at, the other mount is freed and started again.
    #[tokio::test]
    async fn asking_for_mounted_drives_does_not_stop_one_started_meanwhile() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let ids = ["t-drive-restart-a", "t-drive-restart-b"];
        let reader = std::sync::Arc::new(AsyncMutex::new(None));
        let held = reader.clone().lock_owned().await;
        for id in ids {
            set_letter(id, false);
            PENDING_UNMAP.lock().unwrap().insert(
                id.to_string(),
                PendingUnmap {
                    mountpoint: "Z:".to_string(),
                    mapped_share: std::sync::Arc::new(std::sync::Mutex::new(Some(
                        "http://127.0.0.1:52222".to_string(),
                    ))),
                    share_reader: reader.clone(),
                },
            );
        }
        let asking = tokio::spawn(has_mounted_drives());
        let restarted = loop {
            tokio::task::yield_now().await;
            let stopping = STOPPING.lock().unwrap();
            if stopping.contains(ids[0]) {
                break ids[1];
            }
            if stopping.contains(ids[1]) {
                break ids[0];
            }
        };
        PENDING_UNMAP.lock().unwrap().remove(restarted);
        let kills = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let child = MountChild::NeverResolves(kills.clone());
        publish_active_mount(restarted, "D", mounted_letter(child))
            .await
            .expect("setup: start it again");
        drop(held);
        let mounted = asking.await.expect("the question ends");
        let kept = ACTIVE.lock().await.remove(restarted).is_some();
        for id in ids {
            PENDING_UNMAP.lock().unwrap().remove(id);
            TEST_UNMAP_BEHAVIOR.lock().unwrap().remove(id);
        }
        assert_eq!(
            kills.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the new process was not told to end"
        );
        assert!(mounted && kept, "mounted {mounted}, kept {kept}");
    }

    /// While one letter is looked at, a mount that had none left starts.
    #[tokio::test]
    async fn a_mount_started_while_a_letter_is_looked_at_counts() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let (letter, new) = ("t-drive-letter-left", "t-drive-new");
        let reader = std::sync::Arc::new(AsyncMutex::new(None));
        let held = reader.clone().lock_owned().await;
        set_letter(letter, false);
        PENDING_UNMAP.lock().unwrap().insert(
            letter.to_string(),
            PendingUnmap {
                mountpoint: "Z:".to_string(),
                mapped_share: Default::default(),
                share_reader: reader,
            },
        );
        let asking = tokio::spawn(has_mounted_drives());
        while !STOPPING.lock().unwrap().contains(letter) {
            tokio::task::yield_now().await;
        }
        let child = MountChild::NeverResolves(Default::default());
        publish_active_mount(new, "D", mounted_letter(child))
            .await
            .expect("setup: start another one");
        drop(held);
        let mounted = asking.await.expect("the question ends");
        ACTIVE.lock().await.remove(new);
        PENDING_UNMAP.lock().unwrap().remove(letter);
        TEST_UNMAP_BEHAVIOR.lock().unwrap().remove(letter);
        assert!(mounted, "the new mount is running");
    }

    /// The process ended by itself, as after End Task: its letter stays.
    #[tokio::test]
    async fn a_dead_letter_counts_until_the_user_disconnects_it() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-drive-dead-letter";
        set_letter(id, true);
        publish_active_mount(id, "D", mounted_letter(MountChild::AlreadyExited))
            .await
            .expect("setup: publish");
        let first = has_mounted_drives().await;
        let retry = has_mounted_drives().await;
        set_letter(id, false);
        let disconnected = has_mounted_drives().await;
        PENDING_UNMAP.lock().unwrap().remove(id);
        TEST_UNMAP_BEHAVIOR.lock().unwrap().remove(id);
        assert!(first, "a dead letter is left");
        assert!(retry, "and it still is at a retry");
        assert!(!disconnected, "the user disconnected it");
    }

    /// Disconnected in File Explorer and unmounted in the app, in either order:
    /// the update can start without a restart of the app.
    #[tokio::test]
    async fn a_drive_unmounted_and_disconnected_in_either_order_no_longer_counts() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-drive-either-order";
        set_letter(id, true);
        publish_active_mount(id, "D", mounted_letter(MountChild::ExitsImmediately))
            .await
            .expect("setup: publish");
        let unmount = stop_mount(id).await;
        let letter_left = has_mounted_drives().await;
        set_letter(id, false);
        let unmounted_first = has_mounted_drives().await;
        PENDING_UNMAP.lock().unwrap().remove(id);
        assert!(unmount.is_err(), "setup: the letter outlives the unmount");
        assert!(letter_left, "unmounted, the letter is still there");
        assert!(!unmounted_first, "unmounted, then disconnected");

        publish_active_mount(id, "D", mounted_letter(MountChild::ExitsImmediately))
            .await
            .expect("setup: publish again");
        let still_running = has_mounted_drives().await;
        let unmount = stop_mount(id).await;
        let disconnected_first = has_mounted_drives().await;
        TEST_UNMAP_BEHAVIOR.lock().unwrap().remove(id);
        assert!(still_running, "disconnected, its process still runs");
        assert!(unmount.is_ok(), "setup: nothing left to disconnect");
        assert!(!disconnected_first, "disconnected, then unmounted");
    }

    /// Greptile #1685 (7AX0Qr): after Windows drive cleanup fails, refreshing
    /// `list_with_status` must report `MountState::Unmounting` (with an error
    /// hint) instead of `Stopped` so Mount Manager keeps the retry unmount
    /// button available; retrying unmount clears it back to `Stopped`.
    #[cfg(unix)]
    #[tokio::test]
    async fn failed_drive_unmap_shows_unmounting_in_list_and_clears_on_retry() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let id = "t-unmap-list-status";
        let cfg = MountConfig {
            mountpoint: "Z:".to_string(),
            ..test_mount(id, dir.path())
        };
        let registry = MountRegistry {
            storage_mode: StorageMode::Sidecar,
            mounts: vec![cfg],
        };

        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30").kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let pid = child.id().unwrap_or(0);
        publish_active_mount(
            id,
            "WinDriveList",
            ActiveMount {
                child: MountChild::Process(Box::new(child)),
                pid,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
        )
        .await
        .unwrap();

        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string(), true);

        assert!(stop_mount(id).await.is_err());

        // Refreshed list reports Unmounting with cleanup hint (not Stopped).
        let listed = list_with_status_for(registry.clone()).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1.state, MountState::Unmounting);
        assert!(
            listed[0]
                .1
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Z:")),
            "expected cleanup hint in status.error, got: {:?}",
            listed[0].1.error
        );

        // Retry unmount succeeds -> refreshed list reports Stopped cleanly.
        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string(), false);
        stop_mount(id)
            .await
            .expect("retry unmount succeeds once drive unmaps");
        TEST_UNMAP_FAIL
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);

        let listed_after = list_with_status_for(registry).await;
        assert_eq!(listed_after[0].1.state, MountState::Stopped);
        assert!(listed_after[0].1.error.is_none());
    }

    /// CodeRabbit #1685 (7AWzYU): drive a never-resolving child through the
    /// FULL production `stop_mount` and `stop_all` paths under a paused tokio
    /// clock (no TEST_STOP_PAUSE bypass), verifying:
    /// 1) `stop_mount` finishes in bounded time (`STOP_GRACEFUL_TIMEOUT +
    ///    STOP_KILL_TIMEOUT`), invokes `force_kill`, restores the mount to
    ///    `ACTIVE`, clears `STOPPING`, and returns an error.
    /// 2) `stop_all` likewise completes in bounded time and surfaces the error
    ///    without hanging.
    /// 3) Retrying `stop_mount` once the child exits cleanly removes it from
    ///    `ACTIVE` and `STOPPING`.
    #[tokio::test(start_paused = true)]
    async fn stop_mount_and_stop_all_handle_never_resolving_child_end_to_end() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-never-resolving-e2e";
        let kills = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        publish_active_mount(
            id,
            "NeverResolves",
            ActiveMount {
                child: MountChild::NeverResolves(std::sync::Arc::clone(&kills)),
                pid: 0,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
        )
        .await
        .unwrap();

        let t0 = tokio::time::Instant::now();
        let err = stop_mount(id)
            .await
            .expect_err("never-resolving child must fail stop_mount boundedly");
        let elapsed = t0.elapsed();
        assert!(err.contains("did not exit in time"), "{err}");
        assert!(
            elapsed >= STOP_GRACEFUL_TIMEOUT + STOP_KILL_TIMEOUT
                && elapsed
                    < STOP_GRACEFUL_TIMEOUT + STOP_KILL_TIMEOUT + std::time::Duration::from_secs(1),
            "full stop_mount path must complete right after graceful + kill timeouts, got {elapsed:?}"
        );
        #[cfg(not(windows))]
        assert_eq!(
            kills.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "force_kill must fire once on Unix"
        );
        #[cfg(windows)]
        assert!(
            kills.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "force_kill must fire on Windows"
        );
        assert!(
            ACTIVE.lock().await.contains_key(id),
            "failed stop must restore entry to ACTIVE for retry"
        );
        assert!(
            !STOPPING
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(id),
            "STOPPING must be cleared after failed stop"
        );

        // Drive the same stuck mount through `stop_all` too.
        let t1 = tokio::time::Instant::now();
        let errs = stop_all()
            .await
            .expect_err("stop_all must report the unresponsive mount");
        let elapsed_all = t1.elapsed();
        assert!(
            errs.iter().any(|e| e.contains(id)),
            "stop_all errors must name stuck mount: {errs:?}"
        );
        assert!(
            elapsed_all >= STOP_GRACEFUL_TIMEOUT + STOP_KILL_TIMEOUT
                && elapsed_all
                    < STOP_GRACEFUL_TIMEOUT + STOP_KILL_TIMEOUT + std::time::Duration::from_secs(1),
            "stop_all must stay bounded too, got {elapsed_all:?}"
        );

        // Replace stuck child with one that exits cleanly, then verify retry succeeds.
        {
            let mut active = ACTIVE.lock().await;
            active.get_mut(id).unwrap().child = MountChild::ExitsImmediately;
        }
        stop_mount(id)
            .await
            .expect("retry stop_mount succeeds once child exits");
        assert!(!ACTIVE.lock().await.contains_key(id));
        assert!(!STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(id));
    }

    /// CodeRabbit #1685 (7AYfRU): `stop_and_delete_config` holds a `DELETING`
    /// reservation from before stop through config removal so a concurrent
    /// `start_mount` / `publish_active_mount` cannot spawn a live orphan child
    /// after stop completes and before config removal finishes; every delete
    /// failure path (including locked vault) releases the reservation.
    #[tokio::test]
    async fn delete_reservation_blocks_concurrent_start_and_clears_on_failure() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-delete-reservation";
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("mounts.json");
        save_to_sidecar_at(
            &MountRegistry {
                storage_mode: StorageMode::Vault,
                mounts: Vec::new(),
            },
            &sidecar,
        )
        .unwrap();

        // Publish a mount and pause its stop so we hold the exact delete window.
        publish_active_mount(
            id,
            "DeleteRace",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
        )
        .await
        .unwrap();

        let after_stop_entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let after_stop_resume = std::sync::Arc::new(tokio::sync::Notify::new());
        TEST_DELETE_AFTER_STOP_PAUSE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestDeleteAfterStopPause {
                    entered: std::sync::Arc::clone(&after_stop_entered),
                    resume: std::sync::Arc::clone(&after_stop_resume),
                },
            );

        // Capture startup revision BEFORE starting the locked-vault delete so
        // this test detects any unintended revision advance on failure (7Aa1Qu).
        let rev_before_failed_delete = delete_rev_for(id);
        let sidecar_c = sidecar.clone();
        let delete_task = tokio::spawn(async move {
            stop_and_delete_config_with(id, &sidecar_c, Some(1), || (None, 1), false).await
        });
        // Wait until stop_mount_outcome has COMPLETED and STOPPING is clear,
        // while DELETING still guards the gap before config removal (Minor 3852).
        after_stop_entered.notified().await;

        assert!(
            !STOPPING
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(id),
            "STOPPING must already be clear in the post-stop delete window"
        );
        assert!(DELETING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(id));
        let err = publish_active_mount(
            id,
            "DeleteRace",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
        )
        .await
        .expect_err("concurrent start/publish must be refused while delete holds id");
        assert!(
            err.contains("being deleted"),
            "post-stop gap must fail specifically on DELETING: {err}"
        );

        // Release post-stop pause: delete proceeds to vault check, fails because vault is locked.
        after_stop_resume.notify_one();
        let delete_err = delete_task
            .await
            .unwrap()
            .expect_err("locked vault must fail delete");
        assert!(delete_err.contains("locked"), "{delete_err}");

        // Reservation must be cleared on failure so the id is not stuck, and
        // CONFIG_DELETE_REV must stay unchanged so an admitted start succeeds.
        assert!(
            !DELETING
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(id),
            "DELETING reservation must clear on every failure path"
        );
        let reservation = StartingMountGuard::reserve(
            id,
            "DeleteRace",
            &crate::EXITING,
            Some(rev_before_failed_delete),
        )
        .await
        .expect("failed delete must leave the pre-delete revision usable");
        publish_active_mount_with_exiting_and_rev(
            reservation,
            "DeleteRace",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
            &crate::EXITING,
            Some(rev_before_failed_delete),
        )
        .await
        .expect("mount can start again with pre-failure revision once failed delete releases reservation");
        stop_mount(id).await.unwrap();

        // 7AaEWg + Greptile 7AavKH + 7Aa1Qo + 7Abf1N + 7AbgmR:
        let sidecar_del = dir.path().join("mounts-sidecar.json");
        let other_id = "t-delete-other-mount-b";
        let mk_cfg = |cid: &str, auto_start: bool| MountConfig {
            id: cid.to_string(),
            name: cid.to_string(),
            profile: "p".to_string(),
            mountpoint: "/mnt/del".to_string(),
            remote_path: format!("/{cid}"),
            cache_ttl: 60,
            read_only: false,
            allow_other: false,
            auto_start,
            created_at: String::new(),
            account: None,
        };
        save_to_sidecar_at(
            &MountRegistry {
                storage_mode: StorageMode::Sidecar,
                mounts: vec![
                    mk_cfg(id, false),
                    mk_cfg(other_id, false),
                    mk_cfg("backup.one", false),
                    mk_cfg("backup_one", true),
                ],
            },
            &sidecar_del,
        )
        .unwrap();
        let pre_delete_rev_a = delete_rev_for(id);
        let pre_delete_rev_b = delete_rev_for(other_id);
        let action_a = stop_and_delete_config_with(id, &sidecar_del, None, || (None, 0), false)
            .await
            .expect("sidecar delete succeeds");
        assert_eq!(action_a, AutostartDeleteAction::None);

        // 7Abf1N: stale start MUST be rejected BEFORE spawning via StartingMountGuard::reserve.
        let pre_spawn_err =
            StartingMountGuard::reserve(id, "DeleteRace", &crate::EXITING, Some(pre_delete_rev_a))
                .await
                .err()
                .expect("stale start must be rejected at pre-spawn reservation");
        assert!(
            pre_spawn_err.contains("configuration changed"),
            "{pre_spawn_err}"
        );
        let fresh_reservation = StartingMountGuard::reserve(
            id,
            "DeleteRace",
            &crate::EXITING,
            Some(delete_rev_for(id)),
        )
        .await
        .unwrap();
        let stale_err = publish_active_mount_with_exiting_and_rev(
            fresh_reservation,
            "DeleteRace",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
            &crate::EXITING,
            Some(pre_delete_rev_a),
        )
        .await
        .expect_err("start admitted before completed deletion must be refused");
        assert!(stale_err.contains("configuration changed"), "{stale_err}");
        assert!(!ACTIVE.lock().await.contains_key(id));

        // 7AavKH + 7Abf1N: unrelated mount B's unchanged config reserves, blocks
        // concurrent delete while spawning, and publishes cleanly.
        let guard_b = StartingMountGuard::reserve(
            other_id,
            "OtherMountB",
            &crate::EXITING,
            Some(pre_delete_rev_b),
        )
        .await
        .expect("unchanged mount B reserves cleanly before spawn");
        let del_while_starting =
            stop_and_delete_config_with(other_id, &sidecar_del, None, || (None, 0), false)
                .await
                .expect_err("delete must refuse while start holds pre-spawn reservation");
        assert!(
            del_while_starting.contains("currently starting"),
            "{del_while_starting}"
        );
        publish_active_mount_with_exiting_and_rev(
            guard_b,
            "OtherMountB",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
            &crate::EXITING,
            Some(pre_delete_rev_b),
        )
        .await
        .expect("deleting mount A must not block overlapping start of mount B");
        stop_mount(other_id).await.unwrap();

        // 7Aa1Qo: non-owner `backup.one` does not uninstall `backup_one`'s unit;
        // owner `backup_one` does.
        let action_non_owner =
            stop_and_delete_config_with("backup.one", &sidecar_del, None, || (None, 0), false)
                .await
                .unwrap();
        assert_eq!(
            action_non_owner,
            AutostartDeleteAction::None,
            "deleting colliding non-owner mount must not uninstall another mount's autostart"
        );
        let action_owner =
            stop_and_delete_config_with("backup_one", &sidecar_del, None, || (None, 0), false)
                .await
                .unwrap();
        assert_eq!(
            action_owner,
            AutostartDeleteAction::Uninstall {
                remove_unique: false,
                remove_legacy: true,
            },
            "deleting the actual autostart owner must authorize autostart uninstall"
        );

        // 7AbgmR: Prevent new slot collisions AND handle existing legacy
        // collisions by inspecting which mount the installed unit actually starts
        // in BOTH deletion orders.
        let cfg_under = mk_cfg("backup_one", true);
        let cfg_dot = mk_cfg("backup.one", true);
        assert_ne!(
            unique_autostart_slot_key(&cfg_under.id),
            unique_autostart_slot_key(&cfg_dot.id),
            "new autostart installs must never share a unit slot"
        );
        let cli = std::path::Path::new("/usr/bin/aeroftp-cli");
        // Simulate legacy collision where `backup.one` overwrote `backup_one`'s
        // shared unit file (pointing at `/backup.one`, NOT `/backup_one`).
        let legacy_unit_targeting_dot = render_systemd_unit(cli, &cfg_dot);
        assert_eq!(
            autostart_unit_owner_id(&legacy_unit_targeting_dot, &[&cfg_under, &cfg_dot]).as_deref(),
            Some("backup.one")
        );
        // Order 1: Delete `backup.one` (the unit's actual target) while
        // `backup_one` survives -> MUST replace the legacy unit with `backup_one`
        // so next login mounts `/backup_one` (not deleted `/backup.one`)!
        let act_del_dot = plan_autostart_cleanup_on_delete(
            &cfg_dot,
            std::slice::from_ref(&cfg_under),
            Some(&legacy_unit_targeting_dot),
        );
        assert_eq!(
            act_del_dot,
            AutostartDeleteAction::ReplaceLegacyWith {
                remove_unique: true,
                replacement: Box::new(cfg_under.clone()),
            }
        );
        if let AutostartDeleteAction::ReplaceLegacyWith { replacement, .. } = act_del_dot {
            let replaced_unit = render_systemd_unit(cli, &replacement);
            assert!(replaced_unit.contains("/backup_one"));
            assert!(!replaced_unit.contains("/backup.one"));
        }
        // Order 2: Delete `backup_one` while `backup.one` survives and owns the
        // legacy unit -> MUST leave `backup.one`'s legacy unit untouched!
        let act_del_under = plan_autostart_cleanup_on_delete(
            &cfg_under,
            std::slice::from_ref(&cfg_dot),
            Some(&legacy_unit_targeting_dot),
        );
        assert_eq!(
            act_del_under,
            AutostartDeleteAction::None,
            "deleting backup_one must not remove legacy unit owned by surviving backup.one"
        );
        // Also verify legacy units written WITHOUT `# AeroFTP-Mount-ID:` header
        // identify the owner by ExecStart command line.
        let headerless_dot_unit = legacy_unit_targeting_dot
            .lines()
            .filter(|l| !l.starts_with("# AeroFTP-Mount-ID:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            autostart_unit_owner_id(&headerless_dot_unit, &[&cfg_under, &cfg_dot]).as_deref(),
            Some("backup.one")
        );
    }

    /// Windows cleanup preserves unrelated mappings and keeps a matching
    /// mapping pending until it is disconnected manually.
    #[tokio::test]
    async fn windows_drive_cleanup_checks_share_ownership_for_unmapped_replaced_and_matching() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        assert!(drive_target_matches_mount(
            "Remote name       \\\\127.0.0.1@45123\\DavWWWRoot\r\n",
            "http://127.0.0.1:45123"
        ));
        assert!(!drive_target_matches_mount(
            "Remote name       \\\\fileserver\\corp-share\r\n",
            "http://127.0.0.1:45123"
        ));
        assert!(
            !drive_target_matches_mount(
                "Remote name       \\\\127.0.0.1@51001\\DavWWWRoot\r\n",
                "http://127.0.0.1:5100"
            ),
            "port prefix 5100 must not match port 51001"
        );
        assert!(
            !drive_target_matches_mount(
                "Remote name       http://127.0.0.1:51001\r\n",
                "http://127.0.0.1:5100"
            ),
            "HTTP port prefix 5100 must not match port 51001"
        );
        // 7Aa1Qp: same-port subfolder mappings must NOT match the AeroFTP root.
        assert!(
            !drive_target_matches_mount(
                "Remote name       \\\\127.0.0.1@45123\\DavWWWRoot\\other\r\n",
                "http://127.0.0.1:45123"
            ),
            "same-port WebDAV subfolder must not match AeroFTP root"
        );
        assert!(
            !drive_target_matches_mount(
                "Remote name       http://127.0.0.1:45123/other\r\n",
                "http://127.0.0.1:45123"
            ),
            "same-port HTTP subfolder must not match AeroFTP root"
        );
        // Quit can claim EXITING after reservation and before publication.
        let exiting_flag = std::sync::atomic::AtomicBool::new(false);
        let reservation =
            StartingMountGuard::reserve("t-exiting-refused", "ExitingRefused", &exiting_flag, None)
                .await
                .unwrap();
        exiting_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let pub_err = publish_active_mount_with_exiting_and_rev(
            reservation,
            "ExitingRefused",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: String::new(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
            &exiting_flag,
            None,
        )
        .await
        .expect_err("publish must be refused once EXITING is raised");
        assert!(pub_err.contains("quitting"), "{pub_err}");
        assert!(!ACTIVE.lock().await.contains_key("t-exiting-refused"));

        // Case 1: the child never reported a mapping; skip inspection.
        let id1 = "t-win-unmapped-other-share";
        let calls1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id1.to_string(),
                TestUnmapBehavior {
                    current_target: Some("\\\\fileserver\\user-share".to_string()),
                    query_calls: std::sync::Arc::clone(&calls1),
                },
            );
        publish_active_mount(
            id1,
            "UnmappedOther",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: None,
            },
        )
        .await
        .unwrap();
        stop_mount(id1)
            .await
            .expect("unmapped child stops cleanly without touching unrelated share");
        assert_eq!(
            calls1.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an unannounced mapping must not trigger inspection"
        );
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id1);

        // Case 2: an unchanged matching share needs manual cleanup. A later
        // replacement clears pending cleanup without touching the letter.
        let id2 = "t-win-replaced-before-retry";
        let calls2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id2.to_string(),
                TestUnmapBehavior {
                    current_target: Some("\\\\127.0.0.1@51111\\DavWWWRoot".to_string()),
                    query_calls: std::sync::Arc::clone(&calls2),
                },
            );
        publish_active_mount(
            id2,
            "ReplacedBeforeRetry",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(Some(
                    "http://127.0.0.1:51111".to_string(),
                ))),
                share_reader: None,
            },
        )
        .await
        .unwrap();
        assert!(stop_mount(id2).await.is_err());
        assert_eq!(calls2.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id2));

        // Now another share replaces Z: before retry.
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id2.to_string(),
                TestUnmapBehavior {
                    current_target: Some("\\\\nas\\replacement-share".to_string()),
                    query_calls: std::sync::Arc::clone(&calls2),
                },
            );
        stop_mount(id2)
            .await
            .expect("retry sees replacement share and clears pending cleanup");
        assert_eq!(
            calls2.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "the retry only needs one inspection of a replacement mapping"
        );
        assert!(!PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id2));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id2);
    }

    /// CodeRabbit review 6213152952 (mount_manager.rs:1069): a hung `net use`
    /// subprocess must terminate after `DRIVE_UNMAP_TIMEOUT` and return `Err`
    /// without stalling Quit indefinitely.
    #[tokio::test(start_paused = true)]
    async fn windows_drive_cleanup_subprocess_wait_is_bounded_on_hung_command() {
        let kills = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut hung = MountChild::NeverResolves(std::sync::Arc::clone(&kills));
        let t0 = tokio::time::Instant::now();
        let err = wait_drive_command_bounded(&mut hung, DRIVE_UNMAP_TIMEOUT)
            .await
            .expect_err("hung net use must time out");
        assert!(err.contains("timed out"), "{err}");
        assert!(
            t0.elapsed() >= DRIVE_UNMAP_TIMEOUT
                && t0.elapsed() < DRIVE_UNMAP_TIMEOUT + std::time::Duration::from_secs(3),
            "drive cleanup subprocess wait must stay bounded, got {:?}",
            t0.elapsed()
        );
        assert_eq!(
            kills.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "timed-out net use subprocess must be force-killed"
        );
    }

    /// CodeRabbit review 6213152952 (outside-diff mount_manager.rs:1289): if a
    /// stop times out and puts the child back in `ACTIVE`, and the child then
    /// exits before the next stop, `list_with_status_for` reaping that child
    /// must still run Windows drive cleanup and record `PENDING_UNMAP` if it
    /// fails so the row stays `Unmounting` and retryable.
    #[tokio::test(start_paused = true)]
    async fn refresh_reaping_late_exiting_child_preserves_pending_windows_drive_cleanup() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-late-reap-pending-unmap";
        let cfg = MountConfig {
            id: id.to_string(),
            name: "LateReap".to_string(),
            profile: "p".to_string(),
            mountpoint: "Z:".to_string(),
            remote_path: "/".to_string(),
            cache_ttl: 60,
            read_only: false,
            allow_other: false,
            auto_start: false,
            created_at: String::new(),
            account: None,
        };
        let registry = MountRegistry {
            storage_mode: StorageMode::Sidecar,
            mounts: vec![cfg],
        };
        let kills = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestUnmapBehavior {
                    current_target: Some("\\\\127.0.0.1@53333\\DavWWWRoot".to_string()),
                    query_calls: std::sync::Arc::clone(&calls),
                },
            );
        publish_active_mount(
            id,
            "LateReap",
            ActiveMount {
                child: MountChild::NeverResolves(kills),
                pid: 0,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(Some(
                    "http://127.0.0.1:53333".to_string(),
                ))),
                share_reader: None,
            },
        )
        .await
        .unwrap();

        // 1. Stop times out -> entry restored to ACTIVE.
        assert!(stop_mount(id).await.is_err());
        assert!(ACTIVE.lock().await.contains_key(id));

        // 2. Child exits late before next stop; list refresh reaps it.
        {
            let mut active = ACTIVE.lock().await;
            active.get_mut(id).unwrap().child = MountChild::AlreadyExited;
        }
        let listed = list_with_status_for(registry.clone()).await;
        assert_eq!(listed[0].1.state, MountState::Unmounting);
        assert!(
            listed[0]
                .1
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Z:")),
            "late-reaped mount with failed unmap must report pending cleanup: {:?}",
            listed[0].1
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // 3. Subsequent retry unmaps cleanly and transitions to Stopped.
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestUnmapBehavior {
                    current_target: None,
                    query_calls: std::sync::Arc::clone(&calls),
                },
            );
        stop_mount(id)
            .await
            .expect("retry after late reap completes Windows drive cleanup");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        let listed_after = list_with_status_for(registry).await;
        assert_eq!(listed_after[0].1.state, MountState::Stopped);
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
    }

    /// The mount process and the autostart entry are told the account of the
    /// mount, because the CLI reads the servers of whoever is active when it
    /// starts. A mount saved before accounts were recorded tells nothing.
    #[test]
    fn a_mount_command_names_the_account_of_the_mount() {
        let dir = tempfile::tempdir().unwrap();
        let old = test_mount("m1", dir.path());
        let of_an_account = MountConfig {
            account: Some("0a1b".to_string()),
            ..old.clone()
        };
        let cli = Path::new("/usr/bin/aeroftp-cli");
        let args = |cfg: &MountConfig| -> Vec<String> {
            let command = build_mount_command(cli, cfg);
            let args = command.as_std().get_args();
            args.map(|arg| arg.to_string_lossy().into_owned()).collect()
        };
        assert!(args(&of_an_account).ends_with(&["--account".to_string(), "0a1b".to_string()]));
        assert!(!args(&old).contains(&"--account".to_string()));
        let unit = render_systemd_unit(cli, &of_an_account);
        let exec = unit.lines().find(|line| line.starts_with("ExecStart="));
        let exec = exec.expect("setup: the unit starts something");
        assert!(exec.contains(" --account "), "{exec}");
        assert!(exec.contains("0a1b"), "{exec}");
        assert!(!render_systemd_unit(cli, &old).contains("--account"));
    }

    /// Greptile #1685 (7AZ4uh): `build_mount_command` enables the dedicated
    /// share-report channel independent of CLI quiet/json defaults, the parser
    /// accepts the machine marker while rejecting non-loopback URLs, and
    /// `stop_mount` drains any pending share reader before unmapping.
    #[tokio::test]
    async fn windows_share_channel_env_parser_and_drain_work_under_quiet_defaults() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let cfg = MountConfig {
            id: "t-win-channel-cfg".to_string(),
            name: "ChannelCfg".to_string(),
            profile: "p".to_string(),
            mountpoint: "Z:".to_string(),
            remote_path: "/".to_string(),
            cache_ttl: 60,
            read_only: false,
            allow_other: false,
            auto_start: false,
            created_at: String::new(),
            account: None,
        };
        let cmd = build_mount_command(Path::new("aeroftp-cli"), &cfg);
        let has_share_env = cmd.as_std().get_envs().any(|(k, v)| {
            k == WINDOWS_MAPPED_SHARE_ENV && v.and_then(|val| val.to_str()) == Some("1")
        });
        assert!(
            has_share_env,
            "mount command must set {}=1 so quiet/json CLI defaults cannot hide mapped shares",
            WINDOWS_MAPPED_SHARE_ENV
        );

        assert_eq!(
            parse_mapped_share_from_stderr_line(&format!(
                "{} Z: http://127.0.0.1:54321",
                WINDOWS_MAPPED_SHARE_PREFIX
            ))
            .as_deref(),
            Some("http://127.0.0.1:54321")
        );
        assert_eq!(
            parse_mapped_share_from_stderr_line(&format!(
                "{} Z: http://example.com:54321",
                WINDOWS_MAPPED_SHARE_PREFIX
            )),
            None
        );

        let id = "t-win-drain-before-unmap";
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestUnmapBehavior {
                    current_target: Some("\\\\127.0.0.1@54321\\DavWWWRoot".to_string()),
                    query_calls: std::sync::Arc::clone(&calls),
                },
            );
        let share_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot_for_reader = std::sync::Arc::clone(&share_slot);
        let reader = tokio::spawn(async move {
            let stderr = concat!(
                "AEROFTP_MAPPED_SHARE Z: http://127.0.0.1:54321\n",
                "warning: Mapping drive: net use Z: http://127.0.0.1:54322\n",
                "AEROFTP_MAPPED_SHARE Z: http://127.0.0.1:54323\n",
            );
            read_mapped_share(stderr.as_bytes(), &slot_for_reader).await;
        });
        assert!(parse_mapped_share_from_stderr_line(
            "warning: Mapping drive: net use Z: http://127.0.0.1:54322"
        )
        .is_none());
        publish_active_mount(
            id,
            "DrainBeforeUnmap",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: share_slot,
                share_reader: Some(reader),
            },
        )
        .await
        .unwrap();
        let err = stop_mount(id)
            .await
            .expect_err("the first announced share must remain pending for manual cleanup");
        assert!(err.contains("http://127.0.0.1:54321"), "{err}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        PENDING_UNMAP.lock().unwrap().remove(id);
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
    }

    /// 7AaEWi: a remap after returning the final inspection snapshot must
    /// leave the live mapping untouched. An unchanged mapping also needs manual cleanup.
    #[tokio::test]
    async fn windows_drive_remap_after_final_inspection_is_never_disconnected() {
        const EXPECTED: &str = "http://127.0.0.1:55111";
        const REPLACEMENT: &str = "http://127.0.0.1:55112";
        for remap in [false, true] {
            let live = std::cell::Cell::new(EXPECTED);
            let inspections = std::cell::Cell::new(0);
            let err = unmap_windows_drive_with_ops("Z:", Some(EXPECTED), |_| {
                let snapshot = live.get();
                inspections.set(inspections.get() + 1);
                if remap && inspections.get() == 2 {
                    // net use has obtained its second snapshot. Model an
                    // external mapping change before cleanup can act on it.
                    live.set(REPLACEMENT);
                }
                std::future::ready(Ok(Some(snapshot.to_string())))
            })
            .await
            .expect_err("a matching snapshot cannot authorize drive deletion");
            assert!(err.contains("In File Explorer"), "{err}");
            assert_eq!(inspections.get(), 2);
            assert_eq!(live.get(), if remap { REPLACEMENT } else { EXPECTED });
            if remap {
                unmap_windows_drive_with_ops("Z:", Some(EXPECTED), |_| {
                    std::future::ready(Ok(Some(live.get().to_string())))
                })
                .await
                .expect("retry sees the replacement and clears pending cleanup");
            }
        }

        let mut inspections = 0;
        let err = unmap_windows_drive_with_ops("Z:", Some(EXPECTED), |_| {
            inspections += 1;
            std::future::ready(if inspections == 1 {
                Ok(Some(EXPECTED.to_string()))
            } else {
                Err("net use query timed out".to_string())
            })
        })
        .await
        .expect_err("an inconclusive inspection keeps cleanup pending");
        assert!(err.contains("net use query timed out"), "{err}");
        unmap_windows_drive_with_ops("Z:", Some(EXPECTED), |_| {
            std::future::ready(interpret_net_use_query_output(
                false,
                "",
                "The network connection could not be found. NET HELPMSG 2250",
            ))
        })
        .await
        .expect("confirmed absence clears pending cleanup");
        assert!(
            interpret_net_use_query_output(false, "", "System error 53 has occurred.").is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn windows_stalled_share_reader_keeps_cleanup_pending_until_it_finishes() {
        let _active_test = TEST_ACTIVE_LOCK.lock().await;
        let id = "t-win-stalled-reader-retry";
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id.to_string(),
                TestUnmapBehavior {
                    current_target: Some("\\\\127.0.0.1@55222\\DavWWWRoot".to_string()),
                    query_calls: std::sync::Arc::clone(&calls),
                },
            );
        let share_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot_for_reader = std::sync::Arc::clone(&share_slot);
        let release_reader = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_c = std::sync::Arc::clone(&release_reader);
        let reader = tokio::spawn(async move {
            release_c.notified().await;
            *slot_for_reader.lock().unwrap_or_else(|p| p.into_inner()) =
                parse_mapped_share_from_stderr_line(
                    "AEROFTP_MAPPED_SHARE Z: http://127.0.0.1:55222",
                );
        });
        publish_active_mount(
            id,
            "StalledReader",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: share_slot,
                share_reader: Some(reader),
            },
        )
        .await
        .unwrap();
        let err = stop_mount(id)
            .await
            .expect_err("stalled share reader must retain retryable cleanup state");
        assert!(err.contains("retry unmount"), "{err}");
        assert!(PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        release_reader.notify_one();
        let err = stop_mount(id)
            .await
            .expect_err("retry uses the drained share and asks for manual cleanup");
        assert!(err.contains("http://127.0.0.1:55222"), "{err}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .current_target = None;
        stop_mount(id)
            .await
            .expect("manual disconnect clears pending cleanup");
        assert!(!PENDING_UNMAP.lock().unwrap().contains_key(id));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);

        let id_none = "t-win-no-announcement";
        let calls_none = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                id_none.to_string(),
                TestUnmapBehavior {
                    current_target: Some("\\\\fileserver\\other".to_string()),
                    query_calls: std::sync::Arc::clone(&calls_none),
                },
            );
        let reader_none = tokio::spawn(async {});
        publish_active_mount(
            id_none,
            "NoAnnouncement",
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
                mapped_share: std::sync::Arc::new(std::sync::Mutex::new(None)),
                share_reader: Some(reader_none),
            },
        )
        .await
        .unwrap();
        stop_mount(id_none)
            .await
            .expect("confirmed unannounced child stops cleanly without touching unrelated share");
        assert_eq!(calls_none.load(std::sync::atomic::Ordering::SeqCst), 0);
        TEST_UNMAP_BEHAVIOR
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id_none);
    }

    #[test]
    fn an_argument_of_a_login_task_cannot_end_early() {
        for (value, expected) in [
            ("My Profile", r#""My Profile""#),
            (r"/srv/data\", r#""/srv/data\\""#),
            (r#"a" --read-only ""#, r#""a --read-only ""#),
            ("", r#""""#),
        ] {
            assert_eq!(quoted_argument(value), expected, "{value}");
        }
    }

    /// Task Scheduler made the old task only for an administrator, stopped it
    /// after three days and did not start it on battery.
    #[test]
    fn a_login_task_is_for_one_user_and_has_no_limits() {
        let arguments = r#"--profile "Città & <casa>" mount "Z:""#;
        let xml = render_login_task("S-1-5-21-1", r"C:\Più file\aeroftp-cli.exe", arguments);
        let value = |tag: &str| {
            let (_, rest) = xml.split_once(&format!("<{tag}>")).expect(tag);
            let (value, _) = rest.split_once(&format!("</{tag}>")).expect(tag);
            quick_xml::escape::unescape(value).unwrap().into_owned()
        };
        assert!(value("LogonTrigger").contains("<UserId>S-1-5-21-1</UserId>"));
        assert!(value("Principals").contains("<UserId>S-1-5-21-1</UserId>"));
        for (tag, expected) in [
            ("LogonType", "InteractiveToken"),
            ("RunLevel", "LeastPrivilege"),
            ("DisallowStartIfOnBatteries", "false"),
            ("StopIfGoingOnBatteries", "false"),
            ("ExecutionTimeLimit", "PT0S"),
            ("Command", r"C:\Più file\aeroftp-cli.exe"),
            ("Arguments", arguments),
        ] {
            assert_eq!(value(tag), expected, "{tag}");
        }
        assert!(!xml.contains("Città & <casa>"), "written as it is");
    }

    /// What Windows keeps of the task, and that nothing else is left behind.
    #[cfg(windows)]
    #[test]
    fn windows_keeps_a_login_task_as_it_was_made() {
        let slot = format!("test-{}", uuid::Uuid::new_v4());
        let task = task_name_for_slot(&slot);
        let folder = tempfile::tempdir().unwrap();
        let make =
            |task: &str, arguments: &str| create_login_task(folder.path(), task, "cmd", arguments);
        let leftovers = || std::fs::read_dir(folder.path()).unwrap().count();
        make(&task, "/c rem first").expect("the task is made");
        let replaced = make(&task, "/c rem Città & casa");
        let kept = std::fs::read(login_task_file(&task));
        let removed = uninstall_autostart_slot_platform(&slot, true);
        replaced.expect("the task is replaced");
        removed.expect("the task goes");
        let kept: Vec<u16> = kept
            .expect("the file of the task")
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let kept = String::from_utf16(&kept).unwrap();
        for expected in [
            "<LogonTrigger>",
            "<LogonType>InteractiveToken</LogonType>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<Arguments>/c rem Città &amp; casa</Arguments>",
        ] {
            assert!(kept.contains(expected), "{expected} in {kept}");
        }
        assert!(!kept.contains("HighestAvailable"), "{kept}");
        assert_eq!(leftovers(), 0);
        // Refused: an administrator cannot make it either.
        let refused = make("AeroFTP-Mount-test-a/b*", "");
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(leftovers(), 0, "after a refusal");
    }

    /// Delete attempts the shared lock in the pre-insert window of a start
    /// with an unchanged config. A later delete invalidates the same snapshot.
    #[tokio::test]
    async fn deleting_cannot_enter_the_pre_spawn_reservation_window() {
        use std::sync::mpsc;

        let _serial = TEST_ACTIVE_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("mounts.json");
        let id = "t-reservation-delete-interleaving";
        let cfg = MountConfig {
            id: id.to_string(),
            name: "Reservation race".to_string(),
            profile: "test".to_string(),
            remote_path: "/".to_string(),
            mountpoint: dir.path().join("mount").to_string_lossy().into_owned(),
            read_only: false,
            cache_ttl: 30,
            allow_other: false,
            auto_start: false,
            created_at: String::new(),
            account: None,
        };
        save_to_sidecar_at(
            &MountRegistry {
                storage_mode: StorageMode::Sidecar,
                mounts: vec![cfg.clone()],
            },
            &sidecar,
        )
        .unwrap();

        let rev = delete_rev_for(id);
        let exiting = std::sync::atomic::AtomicBool::new(false);
        let (send_delete, receive_delete) = mpsc::channel();
        BEFORE_STARTING_INSERT.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let (send_probe, receive_probe) = mpsc::channel();
                let delete = std::thread::spawn(move || {
                    DELETING_LOCK_PROBE.with(|probe| probe.set(Some(send_probe)));
                    DeletingGuard::acquire(id)
                });
                assert!(
                    receive_probe
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap(),
                    "delete reached the pre-insert window without encountering the shared lock"
                );
                send_delete.send(delete).unwrap();
            })));
        });

        let guard = StartingMountGuard::reserve(id, &cfg.name, &exiting, Some(rev))
            .await
            .expect("an unchanged config must reach the pre-spawn reservation");
        let delete_err = receive_delete
            .try_recv()
            .unwrap()
            .join()
            .unwrap()
            .err()
            .expect("the racing delete must be refused once STARTING is published");
        assert!(delete_err.contains("currently starting"), "{delete_err}");
        publish_active_mount_with_exiting_and_rev(
            guard,
            &cfg.name,
            ActiveMount {
                child: MountChild::ExitsImmediately,
                pid: 0,
                started_at: String::new(),
                mountpoint: cfg.mountpoint.clone(),
                mapped_share: Default::default(),
                share_reader: None,
            },
            &exiting,
            Some(rev),
        )
        .await
        .expect("an unchanged config publishes the mount");
        assert!(ACTIVE.lock().await.contains_key(id));

        stop_and_delete_config_with(id, &sidecar, None, || (None, 0), false)
            .await
            .expect("delete succeeds once the starting reservation ends");
        let stale_err = StartingMountGuard::reserve(id, &cfg.name, &exiting, Some(rev))
            .await
            .err()
            .expect("the same stale config must be refused before spawn");
        assert!(stale_err.contains("configuration changed"), "{stale_err}");
        assert!(!STARTING.lock().unwrap().contains(id));
    }

    /// The mount of another account is not even stopped. The active account can
    /// also change while a mount is being stopped: the registry is not saved
    /// without it then.
    #[test]
    fn a_delete_checks_the_account_again_before_it_saves() {
        use crate::cloud_account::{tests::Bench, DELETE_OF_ANOTHER_ACCOUNT};
        crate::cloud_service::baseline_tests::with_isolated_index(async {
            let _active_test = TEST_ACTIVE_LOCK.lock().await;
            let bench = Bench::new().await;
            let id = "t-delete-of-another-account";
            let dir = tempfile::tempdir().unwrap();
            let sidecar = dir.path().join("mounts.json");
            let mut mount = test_mount(id, dir.path());
            mount.account = bench.key(bench.first);
            upsert_config_at(mount, false, &sidecar, None).unwrap();
            let delete = || stop_and_delete_config_with(id, &sidecar, None, || (None, 0), false);

            bench.activate(bench.second);
            assert_eq!(delete().await.unwrap_err(), DELETE_OF_ANOTHER_ACCOUNT);
            let saved = || load_from_sidecar_strict_at(&sidecar).unwrap().mounts;
            assert_eq!(saved().len(), 1);
            bench.activate(bench.first);
            delete().await.unwrap();
            assert!(saved().is_empty());

            upsert_config(test_mount(id, dir.path()), false).unwrap();
            bench.activate(bench.second);
            let forced = || TEST_STOP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner());
            forced().insert(id.to_string(), StopOutcome::Failed("stopped".to_string()));
            let refused = stop_and_delete_config(id).await.unwrap_err();
            let untouched = forced().remove(id).is_some();
            assert_eq!(refused, DELETE_OF_ANOTHER_ACCOUNT);
            assert!(untouched, "nothing was stopped");
        });
    }

    #[tokio::test]
    async fn start_refuses_reserved_delete_while_teardown_waits_for_active() {
        let _serial = TEST_ACTIVE_LOCK.lock().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let dir = tempfile::tempdir().unwrap();
            let sidecar = dir.path().join("mounts.json");
            let id = "t-delete-waits-for-active";
            let unchanged_id = "t-unchanged-during-delete";
            let config = |id: &str| MountConfig {
                id: id.to_string(),
                name: id.to_string(),
                profile: "test".to_string(),
                remote_path: format!("/{id}"),
                mountpoint: dir.path().join(id).to_string_lossy().into_owned(),
                read_only: false,
                cache_ttl: 30,
                allow_other: false,
                auto_start: false,
                created_at: String::new(),
                account: None,
            };
            let unchanged = config(unchanged_id);
            save_to_sidecar_at(
                &MountRegistry {
                    storage_mode: StorageMode::Sidecar,
                    mounts: vec![config(id), unchanged.clone()],
                },
                &sidecar,
            )
            .unwrap();
            let exiting = std::sync::atomic::AtomicBool::new(false);
            let stale_rev = delete_rev_for(id);
            let unchanged_rev = delete_rev_for(unchanged_id);

            // Queue a real Delete at stop_mount_outcome's ACTIVE acquisition.
            // Polling once installs the deletion reservation before we start.
            let active = ACTIVE.lock().await;
            let mut delete = std::pin::pin!(stop_and_delete_config_with(
                id,
                &sidecar,
                None,
                || (None, 0),
                false,
            ));
            assert!(futures_util::poll!(&mut delete).is_pending());
            assert!(DELETING
                .try_lock()
                .expect("Delete waits with a reservation and a free DELETING mutex")
                .contains(id));

            let mut start = std::pin::pin!(StartingMountGuard::reserve(
                id,
                id,
                &exiting,
                Some(stale_rev),
            ));
            match futures_util::poll!(&mut start) {
                std::task::Poll::Ready(Err(err)) => assert!(err.contains("being deleted"), "{err}"),
                _ => panic!("a start on the deleting id must refuse before waiting for ACTIVE"),
            }
            assert!(!active.contains_key(id));
            assert!(!STARTING.lock().unwrap().contains(id));

            let mut start_unchanged = std::pin::pin!(StartingMountGuard::reserve(
                unchanged_id,
                unchanged_id,
                &exiting,
                Some(unchanged_rev),
            ));
            assert!(futures_util::poll!(&mut start_unchanged).is_pending());
            assert!(STARTING.lock().unwrap().contains(unchanged_id));
            drop(active);

            let (deleted, reservation) = tokio::join!(delete, start_unchanged);
            deleted.expect("Delete must finish once ACTIVE is available");
            let reservation = reservation.expect("unchanged config must complete its reservation");
            assert_eq!(
                load_from_sidecar_strict_at(&sidecar)
                    .unwrap()
                    .mounts
                    .as_slice(),
                std::slice::from_ref(&unchanged)
            );
            assert_eq!(delete_rev_for(unchanged_id), unchanged_rev);
            assert!(!DELETING.lock().unwrap().contains(id));

            let err = StartingMountGuard::reserve(id, id, &exiting, Some(stale_rev))
                .await
                .err()
                .expect("deleted revision must refuse before spawn");
            assert!(err.contains("configuration changed"), "{err}");
            assert!(!ACTIVE.lock().await.contains_key(id));
            assert!(!STARTING.lock().unwrap().contains(id));

            publish_active_mount_with_exiting_and_rev(
                reservation,
                unchanged_id,
                ActiveMount {
                    child: MountChild::ExitsImmediately,
                    pid: 0,
                    started_at: String::new(),
                    mountpoint: unchanged.mountpoint,
                    mapped_share: Default::default(),
                    share_reader: None,
                },
                &exiting,
                Some(unchanged_rev),
            )
            .await
            .expect("unchanged config must publish");
            assert!(ACTIVE.lock().await.contains_key(unchanged_id));
            stop_mount(unchanged_id).await.unwrap();
        })
        .await
        .expect("the real Start/Delete interleaving must complete within five seconds");
    }

    /// Apollo BLOCKER 4 + NITPICK 1: `stop_all` waits boundedly for `STARTING`
    /// and fails closed if a mount spawn is still in flight; `list_with_status`
    /// reports `MountState::Starting`; `autostart_unit_owner_id` does not
    /// prefix-match `remote_path = "/"` against `remote_path = "/sub"`.
    #[tokio::test]
    async fn stop_all_blocks_while_starting_guard_held_and_list_reports_starting() {
        let _lock = TEST_ACTIVE_LOCK.lock().await;
        let exiting = std::sync::atomic::AtomicBool::new(false);
        let id = "t-starting-blocks-stop-all";
        let guard = StartingMountGuard::reserve(id, "StartingMount", &exiting, None)
            .await
            .expect("reserve starting slot");

        let cfg = MountConfig {
            id: id.to_string(),
            name: "StartingMount".to_string(),
            profile: "Prod".to_string(),
            remote_path: "/".to_string(),
            mountpoint: "/mnt/starting".to_string(),
            read_only: false,
            cache_ttl: 30,
            allow_other: false,
            auto_start: false,
            created_at: String::new(),
            account: None,
        };
        let registry = MountRegistry {
            storage_mode: StorageMode::Sidecar,
            mounts: vec![cfg.clone()],
        };
        let statuses = list_with_status_for(registry).await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].1.state, MountState::Starting);

        let errs = stop_all_with_starting_wait(std::time::Duration::from_millis(60))
            .await
            .expect_err("stop_all must refuse while a mount spawn holds STARTING");
        assert!(
            errs.iter()
                .any(|e| e.contains(id) && e.contains("starting")),
            "expected starting refusal for {id}, got: {errs:?}"
        );

        drop(guard);
        stop_all_with_starting_wait(std::time::Duration::from_millis(60))
            .await
            .expect("stop_all succeeds once STARTING clears");

        // NITPICK 1: root remote_path `/` must never prefix-match `/sub` in
        // headerless legacy unit ownership matching.
        let sub_cfg = MountConfig {
            id: "sub-id".to_string(),
            remote_path: "/sub".to_string(),
            ..cfg.clone()
        };
        let unit_for_sub =
            render_systemd_unit(std::path::Path::new("/usr/bin/aeroftp-cli"), &sub_cfg);
        let headerless_sub: String = unit_for_sub
            .lines()
            .filter(|l| !l.trim().starts_with("# AeroFTP-Mount-ID:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            autostart_unit_owner_id(&headerless_sub, &[&cfg, &sub_cfg]).as_deref(),
            Some("sub-id"),
            "root '/' must not shadow '/sub' when matching headerless legacy ExecStart"
        );
    }
}
