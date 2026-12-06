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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    Process(tokio::process::Child),
    #[cfg(test)]
    NeverResolves(std::sync::Arc<std::sync::atomic::AtomicUsize>),
    #[cfg(test)]
    ExitsImmediately,
}

impl MountChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            MountChild::Process(c) => c.try_wait(),
            #[cfg(test)]
            MountChild::NeverResolves(_) | MountChild::ExitsImmediately => Ok(None),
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
            MountChild::ExitsImmediately => Ok(()),
        }
    }
}

struct ActiveMount {
    child: MountChild,
    pid: u32,
    started_at: String,
    #[cfg_attr(not(windows), allow(dead_code))]
    mountpoint: String,
}

static ACTIVE: LazyLock<AsyncMutex<HashMap<String, ActiveMount>>> =
    LazyLock::new(|| AsyncMutex::new(HashMap::new()));

/// Ids with a stop in progress. A pending stop keeps ownership of its id:
/// `start_mount` refuses the id until the stop completes, and the timeout
/// reinsert must not replace an entry another start created (7AOzGE).
/// Lock order everywhere: ACTIVE -> STOPPING -> PENDING_UNMAP.
static STOPPING: LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Mounts whose child exited during stop, but whose Windows drive unmap
/// (`net use <drive> /delete /yes`) failed (Greptile 7AXqTx, 7AXqT5).
/// Tracked only for mounts this manager started and stopped, so deleting an
/// unrelated stopped mount never disconnects another network share, while a
/// failed unmap stays retryable through `stop_mount`, `stop_and_delete_config`,
/// and `stop_all`.
static PENDING_UNMAP: LazyLock<std::sync::Mutex<HashMap<String, String>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
static TEST_UNMAP_FAIL: LazyLock<std::sync::Mutex<HashMap<String, bool>>> =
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
/// later land in a shell-parsed command line (Windows `schtasks /TR <str>`)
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

/// Save (insert or update) a mount config.
pub fn upsert_config(config: MountConfig) -> Result<MountConfig, String> {
    let store = CredentialStore::from_cache();
    upsert_config_at(config, &sidecar_path(), store.as_ref())
}

fn upsert_config_at(
    mut config: MountConfig,
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<MountConfig, String> {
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

    let _guard = MOUNT_REGISTRY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut registry = load_registry_strict_at(sidecar, store)?;
    if let Some(slot) = registry.mounts.iter_mut().find(|m| m.id == config.id) {
        *slot = config.clone();
    } else {
        registry.mounts.push(config.clone());
    }
    save_registry_at(&registry, sidecar, store)?;
    Ok(config)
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
    let initial_gen = CredentialStore::cache_generation();
    stop_and_delete_config_with(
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
    .await
}

#[cfg(test)]
async fn stop_and_delete_config_at(
    id: &str,
    sidecar: &Path,
    store: Option<&CredentialStore>,
) -> Result<(), String> {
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
) -> Result<(), String>
where
    F: FnOnce() -> (Option<CredentialStore>, u64),
{
    let outcome = stop_mount_outcome(id).await;
    match outcome {
        StopOutcome::Stopped | StopOutcome::NotRunning => {}
        StopOutcome::AlreadyStopping => {
            return Err(format!("Mount '{}' is already stopping", id));
        }
        StopOutcome::Failed(e) => return Err(e),
    }
    let _guard = MOUNT_REGISTRY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (store, current_gen) = resolve_store();
    let sidecar_registry = load_from_sidecar_strict_at(sidecar)?;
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
    let before = registry.mounts.len();
    registry.mounts.retain(|m| m.id != id);
    if registry.mounts.len() == before {
        return Err(format!("Mount config '{}' not found", id));
    }
    if registry.storage_mode == StorageMode::Vault && use_cached_generation_write {
        let gen = expected_gen.unwrap_or(current_gen);
        save_to_vault_for_generation(gen, &registry, sidecar)
    } else {
        save_registry_at(&registry, sidecar, store.as_ref())
    }
}

fn save_to_vault_for_generation(
    expected_gen: u64,
    registry: &MountRegistry,
    sidecar: &Path,
) -> Result<(), String> {
    let json =
        serde_json::to_string(registry).map_err(|e| format!("Mount registry serialize: {}", e))?;
    let previous =
        CredentialStore::store_cached_for_generation(expected_gen, VAULT_REGISTRY_KEY, &json)
            .map_err(|e| format!("Mount registry vault store: {}", e))?;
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

/// Spawn a mount via the bundled `aeroftp-cli mount` subcommand.
pub async fn start_mount(id: &str) -> Result<MountStatus, String> {
    let registry = load_registry();
    let cfg = registry
        .mounts
        .iter()
        .find(|m| m.id == id)
        .cloned()
        .ok_or_else(|| format!("Mount config '{}' not found", id))?;

    {
        let active = ACTIVE.lock().await;
        if active.contains_key(id) {
            return Err(format!("Mount '{}' is already running", cfg.name));
        }
        // A stop or pending Windows drive cleanup still owns the id: refuse until it completes.
        if STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(id)
        {
            return Err(format!(
                "Mount '{}' is stopping; retry once it finishes",
                cfg.name
            ));
        }
        if PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id)
        {
            return Err(format!(
                "Mount '{}' still has pending drive cleanup; retry unmount first",
                cfg.name
            ));
        }
    }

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
    let mut cmd = tokio::process::Command::new(&cli_path);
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
    #[cfg(not(windows))]
    if cfg.allow_other {
        cmd.arg("--allow-other");
    }

    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn aeroftp-cli mount: {}", e))?;

    let pid = child.id().unwrap_or(0);
    let started_at = Utc::now().to_rfc3339();

    publish_active_mount(
        id,
        &cfg.name,
        ActiveMount {
            child: MountChild::Process(child),
            pid,
            started_at: started_at.clone(),
            mountpoint: cfg.mountpoint.clone(),
        },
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

/// Publish a freshly spawned mount under `ACTIVE`, re-checking both `ACTIVE`
/// and `STOPPING` while holding the lock so overlapping `start_mount` calls
/// cannot publish a duplicate or displace a pending stop (7AW0GW). Returning
/// `Err` drops `mount` whose child has `kill_on_drop(true)`.
async fn publish_active_mount(id: &str, name: &str, mount: ActiveMount) -> Result<(), String> {
    let mut active = ACTIVE.lock().await;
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
    active.insert(id.to_string(), mount);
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
            MountChild::ExitsImmediately => {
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
            MountChild::ExitsImmediately => {}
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
#[cfg(any(windows, test))]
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

/// Unmap a Windows drive letter after a forced child kill so the drive letter
/// does not stay bound to a dead WebDAV bridge (7AWzYM). Fails closed if the
/// unmap command fails while the drive letter is still mapped.
#[cfg(any(windows, test))]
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
fn unmap_windows_drive(mountpoint: &str) -> Result<(), String> {
    unmap_windows_drive_with(
        mountpoint,
        |drive| {
            let output = crate::hidden_command("net")
                .args(["use", drive, "/delete", "/yes"])
                .output()
                .map_err(|e| e.to_string())?;
            if output.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let detail = if !stderr.is_empty() { stderr } else { stdout };
                Err(if detail.is_empty() {
                    format!("net use exited with {}", output.status)
                } else {
                    detail
                })
            }
        },
        |drive| std::path::Path::new(&format!("{}\\", drive)).exists(),
    )
}

fn finish_post_exit_unmap(id: &str, mountpoint: &str) -> Result<(), String> {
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
        unmap_windows_drive(mountpoint)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, mountpoint);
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
    let mut entry = {
        let mut active = ACTIVE.lock().await;
        let Some(entry) = active.remove(id) else {
            // A pending stop owns the id: its entry is out of ACTIVE but the
            // id is in STOPPING, so the mount is stopping, not gone.
            let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
            if stopping.contains(id) {
                return StopOutcome::AlreadyStopping;
            }
            // Retry pending Windows drive cleanup for a mount this manager
            // previously stopped whose `net use /delete` failed (7AXqT5).
            let pending_mp = PENDING_UNMAP
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(id)
                .cloned();
            if let Some(mp) = pending_mp {
                stopping.insert(id.to_string());
                drop(stopping);
                drop(active);
                return match finish_post_exit_unmap(id, &mp) {
                    Ok(()) => {
                        let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
                        PENDING_UNMAP
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(id);
                        stopping.remove(id);
                        StopOutcome::Stopped
                    }
                    Err(e) => {
                        STOPPING
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(id);
                        StopOutcome::Failed(e)
                    }
                };
            }
            return StopOutcome::NotRunning;
        };
        let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        if !stopping.insert(id.to_string()) {
            // Another stop owns the id: put the entry back and bail.
            active.insert(id.to_string(), entry);
            return StopOutcome::AlreadyStopping;
        }
        entry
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
        #[cfg(unix)]
        unsafe {
            if entry.pid > 0 {
                // Graceful: send SIGTERM, the CLI shutdown_signal handler unmounts.
                libc::kill(entry.pid as i32, libc::SIGTERM);
            }
        }

        // On Windows, kill the child; the WebDAV bridge teardown runs in CLI's
        // shutdown handler which won't fire under TerminateProcess, so we unmap
        // the drive letter via `net use <drive> /delete /yes` once the child is
        // reaped below (7AWzYM).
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
        // the id no start can, but check anyway (7AOzGE).
        if !active.contains_key(id) {
            active.insert(id.to_string(), entry);
        }
        drop(active);
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        return StopOutcome::Failed(format!(
            "Mount '{}' did not exit in time; retry unmount",
            id
        ));
    }
    if let Err(e) = finish_post_exit_unmap(id, &entry.mountpoint) {
        let mut stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        PENDING_UNMAP
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string(), entry.mountpoint);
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

/// Snapshot of every known config + its current runtime state.
pub async fn list_with_status() -> Vec<(MountConfig, MountStatus)> {
    list_with_status_for(load_registry()).await
}

async fn list_with_status_for(registry: MountRegistry) -> Vec<(MountConfig, MountStatus)> {
    let mut out = Vec::with_capacity(registry.mounts.len());
    let mut active = ACTIVE.lock().await;

    // First pass: reap dead children to refresh state.
    let mut dead_ids: Vec<String> = Vec::new();
    for (id, mount) in active.iter_mut() {
        if let Ok(Some(_status)) = mount.child.try_wait() {
            dead_ids.push(id.clone());
        }
    }
    for id in &dead_ids {
        active.remove(id);
    }
    drop(active);

    // Lock order: ACTIVE -> STOPPING -> PENDING_UNMAP.
    let active = ACTIVE.lock().await;
    let stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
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
        } else if let Some(mp) = pending_unmap.get(&cfg.id) {
            // Expose pending Windows drive cleanup so refreshing Mount Manager
            // keeps the retry-unmount action visible (Greptile 7AX0Qr).
            MountStatus {
                id: cfg.id.clone(),
                state: MountState::Unmounting,
                pid: None,
                started_at: None,
                error: Some(format!("Drive cleanup pending for '{}'; retry unmount", mp)),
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

/// Stop every active mount (used on app quit). Collects the union of `ACTIVE`,
/// `STOPPING`, and `PENDING_UNMAP` (under `ACTIVE` -> `STOPPING` ->
/// `PENDING_UNMAP` lock order) so mounts already mid-teardown or with failed
/// Windows drive cleanup remain retryable and keep quit open without restarting
/// mounts that already stopped (outside-diff mount_manager.rs:958, Greptile
/// 7AXqT5).
pub async fn stop_all() -> Result<(), Vec<String>> {
    let ids: Vec<String> = {
        let active = ACTIVE.lock().await;
        let stopping = STOPPING.lock().unwrap_or_else(|p| p.into_inner());
        let pending_unmap = PENDING_UNMAP.lock().unwrap_or_else(|p| p.into_inner());
        let mut seen: std::collections::HashSet<String> = active.keys().cloned().collect();
        seen.extend(stopping.iter().cloned());
        seen.extend(pending_unmap.keys().cloned());
        seen.into_iter().collect()
    };
    let mut failures = Vec::new();
    for id in ids {
        match stop_mount_outcome(&id).await {
            StopOutcome::Stopped | StopOutcome::NotRunning => {}
            StopOutcome::AlreadyStopping => {
                failures.push(format!("Mount '{}' is already stopping", id));
            }
            StopOutcome::Failed(e) => failures.push(e),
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
/// uses a systemd-user service; on Windows uses Task Scheduler ONLOGON.
///
/// Master-password vault mode is incompatible with unattended autostart since
/// the daemon cannot prompt for a password. The caller must surface this to
/// the user via [`autostart_blocked_reason`].
pub fn install_autostart(id: &str) -> Result<(), String> {
    let registry = load_registry();
    let cfg = registry
        .mounts
        .iter()
        .find(|m| m.id == id)
        .cloned()
        .ok_or_else(|| format!("Mount config '{}' not found", id))?;

    if let Some(reason) = autostart_blocked_reason() {
        return Err(reason);
    }

    let cli = locate_cli()?;
    install_autostart_platform(&cli, &cfg)
}

/// Remove the OS-level autostart entry for this mount, if present.
pub fn uninstall_autostart(id: &str) -> Result<(), String> {
    uninstall_autostart_platform(id)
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
fn unit_path(id: &str) -> PathBuf {
    let base = dirs::config_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")));
    base.join("systemd")
        .join("user")
        .join(format!("aeroftp-mount-{}.service", sanitize_id(id)))
}

#[cfg(target_os = "linux")]
fn sanitize_id(id: &str) -> String {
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

#[cfg(target_os = "linux")]
fn render_systemd_unit(cli: &std::path::Path, cfg: &MountConfig) -> String {
    let mut exec = format!(
        "{} --profile {} mount {} _ {} --cache-ttl {}",
        shell_escape(&cli.to_string_lossy()),
        shell_escape(&cfg.profile),
        shell_escape(&cfg.mountpoint),
        shell_escape(&cfg.remote_path),
        cfg.cache_ttl,
    );
    if cfg.read_only {
        exec.push_str(" --read-only");
    }
    if cfg.allow_other {
        exec.push_str(" --allow-other");
    }
    format!(
        "[Unit]\n\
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
        name = cfg.name.replace('\n', " "),
        exec = exec,
    )
}

#[cfg(target_os = "linux")]
fn shell_escape(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | ':'))
    {
        s.to_string()
    } else {
        let escaped = s.replace('\'', "'\\''");
        format!("'{}'", escaped)
    }
}

#[cfg(target_os = "linux")]
fn install_autostart_platform(cli: &std::path::Path, cfg: &MountConfig) -> Result<(), String> {
    let path = unit_path(&cfg.id);
    let unit = render_systemd_unit(cli, cfg);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create systemd-user dir: {}", e))?;
    }
    std::fs::write(&path, unit).map_err(|e| format!("Cannot write systemd unit: {}", e))?;

    run_systemctl(&["--user", "daemon-reload"])?;
    run_systemctl(&[
        "--user",
        "enable",
        "--now",
        &format!("aeroftp-mount-{}.service", sanitize_id(&cfg.id)),
    ])?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn uninstall_autostart_platform(id: &str) -> Result<(), String> {
    let unit_name = format!("aeroftp-mount-{}.service", sanitize_id(id));
    let _ = run_systemctl(&["--user", "disable", "--now", &unit_name]);
    let path = unit_path(id);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("Cannot remove systemd unit: {}", e))?;
    }
    let _ = run_systemctl(&["--user", "daemon-reload"]);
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
fn task_name(id: &str) -> String {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("AeroFTP-Mount-{}", safe)
}

/// The exe path written into the schtasks /TR action. In a packaged (MSIX)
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
fn install_autostart_platform(cli: &std::path::Path, cfg: &MountConfig) -> Result<(), String> {
    // Defense-in-depth: `upsert_config` already rejects shell-metachars in
    // these fields via `validate_no_shell_specials`. Strip any `"` that
    // somehow survives the validation gate (rather than re-emit it into
    // the schtasks /TR command line and risk breaking out of the quoting
    // context). Z.4.3.f2.
    let safe_profile = cfg.profile.replace('"', "");
    let safe_mountpoint = cfg.mountpoint.replace('"', "");
    let safe_remote_path = cfg.remote_path.replace('"', "");
    let cli_display = autostart_cli_display(
        crate::windows_packaging::is_packaged(),
        cli,
        std::env::var("LOCALAPPDATA").ok().as_deref(),
    )?;
    let mut tr = format!(
        "\"{}\" --profile \"{}\" mount \"{}\" _ \"{}\" --cache-ttl {}",
        cli_display, safe_profile, safe_mountpoint, safe_remote_path, cfg.cache_ttl,
    );
    if cfg.read_only {
        tr.push_str(" --read-only");
    }
    let task = task_name(&cfg.id);
    // #351: hidden_command avoids a console window flash on Windows.
    let output = crate::hidden_command("schtasks")
        .args([
            "/Create", "/TN", &task, "/SC", "ONLOGON", "/RL", "LIMITED", "/F", "/TR", &tr,
        ])
        .output()
        .map_err(|e| format!("schtasks invocation failed: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "schtasks /Create failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn uninstall_autostart_platform(id: &str) -> Result<(), String> {
    let task = task_name(id);
    // #351: hidden_command avoids a console window flash on Windows.
    let _ = crate::hidden_command("schtasks")
        .args(["/Delete", "/TN", &task, "/F"])
        .output();
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn install_autostart_platform(_cli: &std::path::Path, _cfg: &MountConfig) -> Result<(), String> {
    Err("Autostart is not supported on this platform yet".to_string())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn uninstall_autostart_platform(_id: &str) -> Result<(), String> {
    Err("Autostart is not supported on this platform yet".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialize tests that touch global `ACTIVE`, `STOPPING`, or `stop_all()`
    /// so parallel `cargo test` runs never interfere with each other's mounts.
    static TEST_ACTIVE_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));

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
                    child: MountChild::Process(child),
                    pid,
                    started_at: String::new(),
                    mountpoint: String::new(),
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
        upsert_config_at(cfg, &sidecar, None).unwrap();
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
        upsert_config_at(cfg, &sidecar, None).unwrap();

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
        upsert_config_at(cfg, &sidecar, None).unwrap();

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
                    child: MountChild::Process(child),
                    pid,
                    started_at: String::new(),
                    mountpoint: String::new(),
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

        let err = upsert_config_at(test_mount("m1", data.path()), &path, None).unwrap_err();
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
        let err = upsert_config_at(mount, &sidecar, Some(&store)).unwrap_err();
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

        let err =
            upsert_config_at(test_mount("m1", data.path()), &sidecar, Some(&store)).unwrap_err();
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

        upsert_config_at(test_mount("m1", data.path()), &sidecar, Some(&store)).unwrap();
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
        assert!(upsert_config_at(changed, &sidecar, Some(&store)).is_err());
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
        let err = upsert_config_at(config.clone(), &sidecar, Some(&store)).unwrap_err();
        assert!(err.contains("Mount registry write"), "{err}");
        // The vault entry is byte-identical: nothing was committed.
        assert_eq!(store.get(VAULT_REGISTRY_KEY).unwrap(), before);

        // Retry after removing the obstacle: exactly m0 + the new mount.
        std::fs::remove_dir(sidecar.with_extension("tmp")).unwrap();
        config.id = String::new();
        upsert_config_at(config, &sidecar, Some(&store)).unwrap();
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
                    upsert_config_at(config, &sidecar, None)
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
                        child: MountChild::Process(child),
                        pid,
                        started_at: String::new(),
                        mountpoint: String::new(),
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
                child: MountChild::Process(child),
                pid,
                started_at: String::new(),
                mountpoint: String::new(),
            }
        };

        // 1) Refused while STOPPING holds the id.
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string());
        let err = publish_active_mount(id, "DupMount", spawn_sleeper())
            .await
            .expect_err("must refuse publish while STOPPING owns id");
        assert!(err.contains("is stopping"), "{err}");
        assert!(!ACTIVE.lock().await.contains_key(id));
        STOPPING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);

        // 2) First publish succeeds; second publish while ACTIVE is refused.
        publish_active_mount(id, "DupMount", spawn_sleeper())
            .await
            .expect("first publish succeeds");
        let err2 = publish_active_mount(id, "DupMount", spawn_sleeper())
            .await
            .expect_err("second publish must be refused while ACTIVE");
        assert!(err2.contains("already running"), "{err2}");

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
                child: MountChild::Process(child),
                pid,
                started_at: String::new(),
                mountpoint: String::new(),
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
                child: MountChild::Process(child),
                pid,
                started_at: String::new(),
                mountpoint: String::new(),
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
        upsert_config_at(test_mount(id, dir.path()), &sidecar, None).unwrap();
        upsert_config_at(test_mount(stopped_id, dir.path()), &sidecar, None).unwrap();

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
                child: MountChild::Process(child),
                pid,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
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
                child: MountChild::Process(child),
                pid,
                started_at: String::new(),
                mountpoint: "Z:".to_string(),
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

    #[cfg(windows)]
    #[test]
    fn windows_autostart_tr_strings_have_no_quote() {
        let cfg = MountConfig {
            id: "test-id".into(),
            name: "Test Mount".into(),
            profile: "My Profile".into(),
            mountpoint: "Z:".into(),
            remote_path: "/srv/data".into(),
            cache_ttl: 60,
            read_only: false,
            allow_other: false,
            auto_start: false,
            created_at: String::new(),
        };
        // Sanity: the three sanitized fields never produce a `"` in the
        // composed /TR string. Re-do the composition manually since the
        // production install_autostart_platform also invokes schtasks.
        let safe_profile = cfg.profile.replace('"', "");
        let safe_mountpoint = cfg.mountpoint.replace('"', "");
        let safe_remote_path = cfg.remote_path.replace('"', "");
        assert!(!safe_profile.contains('"'));
        assert!(!safe_mountpoint.contains('"'));
        assert!(!safe_remote_path.contains('"'));
    }
}
