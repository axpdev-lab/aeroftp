// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroFTP Universal Credential Vault
// Single encrypted vault for ALL credential types:
// - Server passwords (server_{id})
// - OAuth tokens (oauth_{provider}_*)
// - AI API keys (ai_apikey_{provider})
//
// Two modes:
// - Auto mode (default): passphrase stored in OS keyring, vault.key stores only a mode marker
// - Master mode (optional): vault.key passphrase encrypted with Argon2id(user_password) + AES-GCM
//
// v2.0: February 2026

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::{info, warn};
use zeroize::{Zeroize, Zeroizing};

// Cached unlocked vault state: (vault.db path, vault_key)
//
// M15 SECURITY NOTE: The 32-byte vault key is held in a static Mutex in user-space memory.
// Ideally we would use mlock(2) to prevent the OS from swapping this page to disk, but:
// 1. mlock requires platform-specific unsafe code (libc::mlock on Unix, VirtualLock on Windows)
// 2. The static Mutex<Option<...>> layout doesn't guarantee the key bytes are page-aligned
// 3. secrecy::SecretBox (used elsewhere) doesn't support mlock either
// This means the key could theoretically be written to swap. On modern systems with encrypted
// swap (default on macOS, optional on Linux with LUKS), this risk is mitigated.
// TODO: Consider wrapping in a custom MlockedBox<[u8; 32]> if threat model requires it.
static VAULT_CACHE: Mutex<Option<(PathBuf, [u8; 32])>> = Mutex::new(None);

thread_local! {
    /// VAULT_CACHE locks this thread holds, for the lock order check.
    static VAULT_CACHE_HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// [`VAULT_CACHE`] locked through [`lock_vault_cache`], counted per thread so
/// [`VaultWriteGuard::acquire`] can assert that no path waits for the vault
/// lock while it holds the cache (lock order).
struct VaultCacheLock(std::sync::MutexGuard<'static, Option<(PathBuf, [u8; 32])>>);

impl std::ops::Deref for VaultCacheLock {
    type Target = Option<(PathBuf, [u8; 32])>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for VaultCacheLock {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for VaultCacheLock {
    fn drop(&mut self) {
        VAULT_CACHE_HELD.with(|held| held.set(held.get().saturating_sub(1)));
    }
}

/// The only way to lock [`VAULT_CACHE`]; `Err` when the mutex is poisoned.
fn lock_vault_cache() -> Result<VaultCacheLock, ()> {
    let cache = VAULT_CACHE.lock().map_err(|_| ())?;
    VAULT_CACHE_HELD.with(|held| held.set(held.get() + 1));
    Ok(VaultCacheLock(cache))
}

fn vault_cache_held() -> bool {
    VAULT_CACHE_HELD.with(|held| held.get() > 0)
}
static VAULT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The refusal a store bound to a session ([`CredentialStore::reopen`]) reports
/// once that session ended: the deferred write it was made for no longer runs,
/// and neither does anything that write's caller does first.
pub(crate) const DEFERRED_WRITE_REFUSED: &str =
    "the vault was locked or reopened; the deferred write is refused";

// Serializes vault writes between the threads of one process. Writes between
// processes (GUI, CLI, MCP) are serialized by `vault.db.lock`; both are held
// together by a `VaultWriteGuard`.
//
// Lock order, outermost first. A path that holds more than one takes them in
// this order and never the reverse:
//   1. the first-run init lock file (`acquire_init_lock`)
//   2. the keyring claim lock (`claim_slot_in`, `release_slot_in`, and the
//      adoption in `load_passphrase_in`)
//   3. VAULT_WRITE_LOCK
//   4. vault.db.lock
//   5. a source folder's vault.db.lock, file only (`VaultFolderLock`), taken
//      by the portable copy after the destination's guard
//   6. VAULT_CACHE: the GUI config update reads it under its guard; no path
//      waits for a guard while holding it (`VaultWriteGuard::acquire` asserts
//      it in debug builds, through `lock_vault_cache`)
// 3 and 4 are only ever taken together, by `VaultWriteGuard::acquire`, within
// one deadline. While a guard is held nothing reads or writes the keyring
// (claim, release, passphrase load), derives a master-password key, or calls
// `open_and_cache` or `clear_cache`: those run before the guard is taken or
// after it is dropped, and a path that prepared outside the guard reads
// vault.key again under it. The claim lock asserts the keyring part in debug
// builds; VAULT_CACHE is only ever locked through `lock_vault_cache`.
static VAULT_WRITE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) const VAULT_FILENAME: &str = "vault.db";
/// Why an open stopped without writing: vault.key changed under it.
const VAULT_KEY_CHANGED: &str = "vault.key changed while the vault was being opened; try again";
pub(crate) const VAULTKEY_FILENAME: &str = "vault.key";
/// Beside vault.db; never copied or migrated, it only serializes writers.
const VAULT_LOCK_FILENAME: &str = "vault.db.lock";
/// How long a writer waits for another process to finish its write.
const VAULT_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

// vault.key binary format constants
const VAULTKEY_MAGIC: &[u8; 8] = b"AEROVKEY";
const VAULTKEY_VERSION: u8 = 2;
const MODE_LEGACY_AUTO_CLEAR: u8 = 0x00;
const MODE_MASTER: u8 = 0x01;
const MODE_AUTO_KEYRING: u8 = 0x02;
const PASSPHRASE_LEN: usize = 64;
const KEYRING_SERVICE: &str = "com.aeroftp.AeroFTP";
/// Marks the vault.key trailer that names a non-default keyring account.
const SLOT_TRAILER_MAGIC: &[u8; 4] = b"SLOT";

/// Which install's keyring slot to use. An install with its OWN config
/// directory (portable, Flatpak, Snap) keeps its own vault.db, so it must NOT
/// share the passphrase slot with a native install: the vault passphrase is
/// auto-generated (AutoKeyring mode) and lives only in the OS keyring, so a
/// fresh vault in one install would overwrite the other's passphrase in the
/// shared slot and permanently lock its vault. The slot therefore follows the
/// same isolation boundary as the config directory. `.deb`, `.rpm` and AppImage
/// all share `~/.config/aeroftp`, so they legitimately share the native slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KeyringScope {
    Native,
    Portable,
    Flatpak,
    Snap,
}

fn keyring_scope() -> KeyringScope {
    if crate::portable::is_portable() {
        KeyringScope::Portable
    } else if crate::portable::is_flatpak() {
        KeyringScope::Flatpak
    } else if std::env::var_os("SNAP").is_some() {
        KeyringScope::Snap
    } else {
        KeyringScope::Native
    }
}

/// Keyring account name. Each isolated install scope gets its own slot so it can
/// never overwrite another install's vault passphrase; debug builds get their
/// own slot too, so a dev vault init cannot replace the release passphrase. All
/// variants share `KEYRING_SERVICE`, so Credential Manager / Keychain / libsecret
/// still groups AeroFTP entries together.
fn keyring_account_for(scope: KeyringScope, debug: bool) -> &'static str {
    use KeyringScope::*;
    match (scope, debug) {
        (Portable, true) => "vault-passphrase-portable-dev",
        (Portable, false) => "vault-passphrase-portable",
        (Flatpak, true) => "vault-passphrase-flatpak-dev",
        (Flatpak, false) => "vault-passphrase-flatpak",
        (Snap, true) => "vault-passphrase-snap-dev",
        (Snap, false) => "vault-passphrase-snap",
        (Native, true) => "vault-passphrase-dev",
        (Native, false) => "vault-passphrase",
    }
}

fn keyring_account() -> &'static str {
    keyring_account_for(keyring_scope(), cfg!(debug_assertions))
}

// ============ Error Types ============

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("Vault not initialized")]
    VaultNotInitialized,
    #[error("Invalid master password")]
    InvalidMasterPassword,
    #[error("Credential not found: {0}")]
    NotFound(String),
    #[error("Encryption error: {0}")]
    Encryption(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serialization(String),
    #[error("Invalid vault.key format")]
    InvalidKeyFile,
    #[error("Master password already set")]
    MasterAlreadySet,
    #[error("Master password not set")]
    MasterNotSet,
    #[error("Password must be at least 8 characters")]
    PasswordTooShort,
    #[error("This vault has 2FA enabled; a TOTP code is required (set AEROFTP_TOTP_CODE)")]
    TotpRequired,
    #[error("Invalid TOTP code")]
    TotpInvalid,
    #[error("Too many wrong master passwords; try again in {0}s")]
    Throttled(u64),
}

// ============ Master password throttle (M69) ============

/// Wrong master passwords one vault accepts before the next check must wait.
const THROTTLE_THRESHOLD: u32 = 5;
/// Wait after the threshold is reached, doubled by each further wrong password.
const THROTTLE_BASE_DELAY_SECS: u64 = 30;
/// Longest wait (15 minutes).
const THROTTLE_MAX_DELAY_SECS: u64 = 900;

/// Wrong master passwords counted against one vault in this process.
struct MasterFailures {
    count: u32,
    until: Option<std::time::Instant>,
}

/// Every check of a master password goes through `decrypt_passphrase`, so the
/// GUI lock screen, disabling and changing the password in Settings, the CLI and
/// the MCP server share this one count. It is keyed by the salt of `vault.key`,
/// which is random per vault, so two vaults in one process never throttle each
/// other.
///
/// The count lives in memory and ends with the process. It slows guesses made
/// through AeroFTP; it is not a defence against someone who copied `vault.key`,
/// who can guess offline without AeroFTP. Against that, Argon2id and the
/// strength of the password are the barrier.
static MASTER_FAILURES: Mutex<Option<HashMap<[u8; 32], MasterFailures>>> = Mutex::new(None);

fn master_failures() -> std::sync::MutexGuard<'static, Option<HashMap<[u8; 32], MasterFailures>>> {
    MASTER_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `Err(Throttled)` while the vault with this salt must wait.
fn check_master_throttle(salt: &[u8; 32]) -> Result<(), CredentialError> {
    let now = std::time::Instant::now();
    let remaining = master_failures()
        .as_ref()
        .and_then(|map| map.get(salt))
        .and_then(|failures| failures.until)
        .and_then(|until| until.checked_duration_since(now))
        .filter(|left| !left.is_zero());
    match remaining {
        Some(left) => Err(CredentialError::Throttled(
            left.as_millis().div_ceil(1000) as u64
        )),
        None => Ok(()),
    }
}

/// Count one wrong master password; from the threshold on, set the wait.
fn record_master_failure(salt: &[u8; 32]) {
    let mut guard = master_failures();
    let failures = guard
        .get_or_insert_with(HashMap::new)
        .entry(*salt)
        .or_insert(MasterFailures {
            count: 0,
            until: None,
        });
    failures.count = failures.count.saturating_add(1);
    if failures.count >= THROTTLE_THRESHOLD {
        let excess = failures.count - THROTTLE_THRESHOLD;
        let delay_secs = THROTTLE_BASE_DELAY_SECS
            .saturating_mul(1u64 << excess.min(10))
            .min(THROTTLE_MAX_DELAY_SECS);
        failures.until =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(delay_secs));
        warn!(
            "Master password throttled: {} wrong attempts, next check in {}s",
            failures.count, delay_secs
        );
    }
}

/// A right master password ends the count for its vault.
fn clear_master_failures(salt: &[u8; 32]) {
    if let Some(map) = master_failures().as_mut() {
        map.remove(salt);
    }
}

// ============ Vault File Format (vault.db) ============

#[derive(Serialize, Deserialize)]
struct VaultFile {
    version: u32,
    verify_nonce: Vec<u8>, // 12 bytes - nonce for verification token
    verify_data: Vec<u8>,  // encrypted "aeroftp_vault_v2_ok" for key verification
    entries: HashMap<String, VaultEntry>,
}

#[derive(Serialize, Deserialize, Clone)]
struct VaultEntry {
    nonce: Vec<u8>, // 12 bytes
    data: Vec<u8>,  // [ciphertext][tag 16B]
}

// ============ VaultKeyFile (vault.key) ============

/// Represents the vault.key file that stores the passphrase
struct VaultKeyFile {
    mode: VaultKeyMode,
}

/// Which keyring account holds an AutoKeyring vault's passphrase.
///
/// The keyring is OS-global: every config directory of one install scope and
/// build type maps to the same default account, so a vault created in a second
/// config directory (a script, a test, a second `XDG_CONFIG_HOME`) used to
/// overwrite the passphrase of the vault already using that account, and that
/// vault could never be opened again. A vault now records the account it was
/// given, and a fresh vault takes the default account only when it is empty.
#[derive(Clone, Debug, PartialEq, Eq)]
enum KeyringSlot {
    /// This install scope's default account (`keyring_account()`). Written as the
    /// original 12-byte record, so every earlier version still reads it.
    Default,
    /// A named account, chosen because the default one already held a value.
    /// Written after the 12-byte record, where earlier versions do not look.
    Named(String),
}

impl KeyringSlot {
    /// The keyring account this slot names.
    fn account(&self) -> &str {
        self.account_or(keyring_account())
    }

    /// The keyring account this slot names, `default_account` for the default one.
    fn account_or<'a>(&'a self, default_account: &'a str) -> &'a str {
        match self {
            KeyringSlot::Default => default_account,
            KeyringSlot::Named(account) => account,
        }
    }
}

enum VaultKeyMode {
    /// Legacy passphrase stored in cleartext on disk. Only used for migration.
    LegacyAuto { passphrase: [u8; PASSPHRASE_LEN] },
    /// Passphrase stored in the OS credential manager, in `slot`.
    AutoKeyring { slot: KeyringSlot },
    /// Passphrase encrypted with Argon2id(user_password) + AES-256-GCM
    Master {
        salt: [u8; 32],
        nonce: [u8; 12],
        encrypted_passphrase: Vec<u8>, // 64 bytes passphrase + 16 bytes GCM tag = 80 bytes
    },
}

impl VaultKeyFile {
    /// Get vault.key path
    fn path() -> Result<PathBuf, CredentialError> {
        let dir = config_dir()?;
        Ok(dir.join(VAULTKEY_FILENAME))
    }

    /// Check if vault.key exists
    fn exists() -> bool {
        Self::path().map(|p| p.exists()).unwrap_or(false)
    }

    /// Check if vault.key is in master mode (without reading passphrase)
    fn is_master_mode() -> bool {
        let path = match Self::path() {
            Ok(p) => p,
            Err(_) => return false,
        };
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(_) => return false,
        };
        // Magic(8) + Version(1) + Mode(1)
        if data.len() < 10 {
            return false;
        }
        if &data[0..8] != VAULTKEY_MAGIC {
            return false;
        }
        data[9] == MODE_MASTER
    }

    /// Serialize to bytes
    fn to_bytes(&self) -> Vec<u8> {
        let mut data = Vec::with_capacity(140);
        data.extend_from_slice(VAULTKEY_MAGIC);
        data.push(VAULTKEY_VERSION);

        match &self.mode {
            VaultKeyMode::LegacyAuto { passphrase } => {
                data.push(MODE_LEGACY_AUTO_CLEAR);
                data.extend_from_slice(passphrase);
                data.extend_from_slice(&[0u8; 2]); // padding
            }
            VaultKeyMode::AutoKeyring { slot } => {
                data.push(MODE_AUTO_KEYRING);
                data.extend_from_slice(&[0u8; 2]); // padding
                if let KeyringSlot::Named(account) = slot {
                    // Earlier versions parse the 12 bytes above and stop there.
                    data.extend_from_slice(SLOT_TRAILER_MAGIC);
                    data.push(account.len() as u8);
                    data.extend_from_slice(account.as_bytes());
                }
            }
            VaultKeyMode::Master {
                salt,
                nonce,
                encrypted_passphrase,
            } => {
                data.push(MODE_MASTER);
                data.extend_from_slice(salt);
                data.extend_from_slice(nonce);
                data.extend_from_slice(encrypted_passphrase);
                data.extend_from_slice(&[0u8; 2]); // padding
            }
        }
        data
    }

    /// Parse from bytes
    fn from_bytes(data: &[u8]) -> Result<Self, CredentialError> {
        // Minimum: magic(8) + version(1) + mode(1) + padding(2) = 12
        if data.len() < 12 {
            return Err(CredentialError::InvalidKeyFile);
        }
        if &data[0..8] != VAULTKEY_MAGIC {
            return Err(CredentialError::InvalidKeyFile);
        }
        if data[8] != VAULTKEY_VERSION {
            return Err(CredentialError::InvalidKeyFile);
        }

        let mode_byte = data[9];
        match mode_byte {
            MODE_LEGACY_AUTO_CLEAR => {
                if data.len() < 76 {
                    return Err(CredentialError::InvalidKeyFile);
                }
                let mut passphrase = [0u8; PASSPHRASE_LEN];
                passphrase.copy_from_slice(&data[10..10 + PASSPHRASE_LEN]);
                Ok(VaultKeyFile {
                    mode: VaultKeyMode::LegacyAuto { passphrase },
                })
            }
            MODE_AUTO_KEYRING => Ok(VaultKeyFile {
                mode: VaultKeyMode::AutoKeyring {
                    slot: Self::slot_from_trailer(&data[12..])?,
                },
            }),
            MODE_MASTER => {
                // magic(8) + ver(1) + mode(1) + salt(32) + nonce(12) + enc_passphrase(80) + padding(2) = 136
                if data.len() < 136 {
                    return Err(CredentialError::InvalidKeyFile);
                }
                let mut salt = [0u8; 32];
                salt.copy_from_slice(&data[10..42]);
                let mut nonce = [0u8; 12];
                nonce.copy_from_slice(&data[42..54]);
                let encrypted_passphrase = data[54..134].to_vec();
                Ok(VaultKeyFile {
                    mode: VaultKeyMode::Master {
                        salt,
                        nonce,
                        encrypted_passphrase,
                    },
                })
            }
            _ => Err(CredentialError::InvalidKeyFile),
        }
    }

    /// Parse what follows the 12-byte AutoKeyring record: nothing (the default
    /// account, as every earlier version wrote it) or a `SLOT` trailer naming the
    /// account. Anything else is refused rather than guessed at.
    fn slot_from_trailer(rest: &[u8]) -> Result<KeyringSlot, CredentialError> {
        if rest.is_empty() {
            return Ok(KeyringSlot::Default);
        }
        let header = SLOT_TRAILER_MAGIC.len() + 1;
        if rest.len() < header || &rest[..SLOT_TRAILER_MAGIC.len()] != SLOT_TRAILER_MAGIC {
            return Err(CredentialError::InvalidKeyFile);
        }
        let len = rest[SLOT_TRAILER_MAGIC.len()] as usize;
        if rest.len() != header + len {
            return Err(CredentialError::InvalidKeyFile);
        }
        let account =
            std::str::from_utf8(&rest[header..]).map_err(|_| CredentialError::InvalidKeyFile)?;
        if !is_named_slot_account(account) {
            return Err(CredentialError::InvalidKeyFile);
        }
        Ok(KeyringSlot::Named(account.to_string()))
    }

    /// Read vault.key from disk
    fn read() -> Result<Self, CredentialError> {
        Self::read_in(&config_dir()?)
    }

    /// Read the vault.key of the config folder `dir`.
    fn read_in(dir: &Path) -> Result<Self, CredentialError> {
        let path = dir.join(VAULTKEY_FILENAME);
        if !path.exists() {
            return Err(CredentialError::VaultNotInitialized);
        }
        let data = with_acl_repair(&path, || std::fs::read(&path))?;
        Self::from_bytes(&data)
    }

    /// Write vault.key to disk with secure permissions, under the vault lock.
    /// Write vault.key into the config folder `guard` locks.
    fn write(&self, guard: &VaultWriteGuard) -> Result<(), CredentialError> {
        write_atomically(&guard.dir.join(VAULTKEY_FILENAME), &self.to_bytes(), guard)
    }

    /// Decrypt passphrase using master password (master mode only)
    fn decrypt_passphrase(&self, password: &str) -> Result<[u8; PASSPHRASE_LEN], CredentialError> {
        match &self.mode {
            VaultKeyMode::LegacyAuto { passphrase } => Ok(*passphrase),
            VaultKeyMode::AutoKeyring { slot } => load_passphrase_from_keyring(slot),
            VaultKeyMode::Master {
                salt,
                nonce,
                encrypted_passphrase,
            } => {
                check_master_throttle(salt)?;
                let key = Zeroizing::new(
                    crate::crypto::derive_key_strong(password, salt)
                        .map_err(CredentialError::Encryption)?,
                );
                let Ok(mut plaintext) =
                    crate::crypto::decrypt_aes_gcm(&key, nonce, encrypted_passphrase)
                else {
                    record_master_failure(salt);
                    return Err(CredentialError::InvalidMasterPassword);
                };
                clear_master_failures(salt);
                if plaintext.len() != PASSPHRASE_LEN {
                    plaintext.zeroize();
                    return Err(CredentialError::InvalidKeyFile);
                }
                let mut passphrase = [0u8; PASSPHRASE_LEN];
                passphrase.copy_from_slice(&plaintext);
                plaintext.zeroize();
                Ok(passphrase)
            }
        }
    }
}

/// What a keyring account holds, read before anything is written to it.
enum SlotContent {
    Empty,
    Holds(Zeroizing<String>),
    /// The keyring answered with an error other than "no such entry", so the
    /// account may hold a value: it is treated as taken, never as free.
    Unreadable(String),
}

/// The keyring operations the vault needs, behind a seam so tests can run the
/// slot rules against an in-memory keyring instead of the user's real one.
trait PassphraseSlots {
    /// What `account` holds, read without changing it.
    fn read(&self, account: &str) -> SlotContent;
    /// Store `encoded` (a base64 passphrase) in `account`, replacing whatever
    /// is there: callers decide whether that is allowed.
    fn write(&self, account: &str, encoded: &str) -> Result<(), String>;
    /// Remove `account`; a missing entry is not an error.
    fn delete(&self, account: &str);
    /// Wait for the lock that every read-then-write of these accounts holds,
    /// shared by all processes of this user; held until the guard is dropped.
    fn lock(&self) -> Result<ClaimLock, String>;
}

/// Held from the read of an account through its write and read-back. Without
/// it two processes on different config folders (two first runs started
/// together) both find the default account empty, and the second write
/// replaces the first vault's key. The keyring has no portable create-if-absent.
struct ClaimLock {
    _guard: Box<dyn std::any::Any>,
}

const CLAIM_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The lock file, in a folder every process of this user that shares the
/// keyring sees whatever its config folder.
fn claim_lock_path() -> Result<PathBuf, String> {
    let dir =
        claim_lock_folder().ok_or("no runtime, cache or temporary folder for the keyring lock")?;
    #[cfg(unix)]
    // SAFETY: getuid never fails and has no preconditions.
    let name = format!("aeroftp-keyring-{}.lock", unsafe { libc::getuid() });
    #[cfg(not(unix))]
    let name = "aeroftp-keyring.lock".to_string();
    Ok(dir.join(name))
}

/// The folder for the locks every process of this user sees, whatever its
/// config folder.
pub(crate) fn claim_lock_folder() -> Option<PathBuf> {
    claim_lock_dir(
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        std::env::var_os("FLATPAK_ID"),
        claim_lock_fallback_dir(),
    )
}

/// The per-user runtime folder on Linux; in a Flatpak the per-app one under
/// it, which the app's instances share while each sees its own runtime
/// folder. Without a runtime folder, `fallback`.
fn claim_lock_dir(
    runtime: Option<PathBuf>,
    flatpak_id: Option<std::ffi::OsString>,
    fallback: Option<PathBuf>,
) -> Option<PathBuf> {
    let runtime = runtime.filter(|dir| dir.is_dir());
    let flatpak_app = flatpak_id
        .zip(runtime.clone())
        .map(|(id, dir)| dir.join("app").join(id))
        .filter(|dir| dir.is_dir());
    flatpak_app.or(runtime).or(fallback)
}

/// Where the lock goes without a runtime folder (an SSH session without
/// logind, a container, cron): a folder other users cannot write to. On Linux
/// that is the user's cache folder, never the shared /tmp, where another user
/// could create the lock file first and make every claim fail. The temporary
/// folder is per user on macOS and Windows.
fn claim_lock_fallback_dir() -> Option<PathBuf> {
    if cfg!(all(unix, not(target_os = "macos"))) {
        let dir = dirs::cache_dir()?;
        let _ = std::fs::create_dir_all(&dir);
        Some(dir)
    } else {
        Some(std::env::temp_dir())
    }
}

/// The keyring lock file, locked by this process. The lock ends when this is
/// dropped, not when the last descriptor of the file closes: a child another
/// thread forks meanwhile holds a copy of every descriptor until it execs,
/// and the lock belongs to the open file description that copy shares.
#[derive(Debug)]
pub(crate) struct HeldLock(std::fs::File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) enum FileLockError {
    Open(std::io::Error),
    Busy,
    Lock(std::io::Error),
}

/// Whether an open failed because this process, or the system, has no file
/// descriptor left. It says nothing about who holds the file, and passes.
pub(crate) fn out_of_files(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    let codes = [libc::EMFILE, libc::ENFILE];
    // ERROR_TOO_MANY_OPEN_FILES
    #[cfg(not(unix))]
    let codes = [4];
    error
        .raw_os_error()
        .is_some_and(|code| codes.contains(&code))
}

/// Lock `path` exclusively, creating it 0600, waiting up to `wait` for another
/// holder. The OS releases the lock when its holder exits, so a crash leaves
/// nothing stale.
pub(crate) fn lock_file_waiting(
    path: &Path,
    wait: std::time::Duration,
) -> Result<HeldLock, FileLockError> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    // Nobody else needs to open it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path).map_err(FileLockError::Open)?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(HeldLock(file)),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(FileLockError::Busy),
            Err(std::fs::TryLockError::Error(e)) => return Err(FileLockError::Lock(e)),
        }
    }
}

/// Exclusive right to write the vault files of one config folder: the
/// in-process `VAULT_WRITE_LOCK` and the cross-process `vault.db.lock`.
/// Every writer of vault.db or vault.key takes one before it reads what it is
/// about to change, so the read is fresh and no other process can write in
/// between. The writers require it as an argument, so a new caller cannot
/// skip it. Fields drop in order: the file lock is released before the mutex.
pub(crate) struct VaultWriteGuard {
    dir: PathBuf,
    _file: HeldLock,
    _thread: std::sync::MutexGuard<'static, ()>,
}

/// The cross-process lock of another config folder, without this process's
/// write mutex: a portable copy holds it on the source folder, after taking
/// the destination's [`VaultWriteGuard`] (lock order 5), so another process
/// cannot reset or re-initialise the source vault halfway through the copy.
/// A second guard would wait on the mutex the first one holds.
pub(crate) struct VaultFolderLock {
    _file: HeldLock,
}

impl VaultFolderLock {
    /// `Ok(None)` when the lock file cannot be created there (a read-only
    /// source): nothing of this install writes that folder then.
    pub(crate) fn acquire(dir: &Path) -> Result<Option<Self>, CredentialError> {
        Self::acquire_waiting(dir, VAULT_LOCK_WAIT)
    }

    fn acquire_waiting(
        dir: &Path,
        wait: std::time::Duration,
    ) -> Result<Option<Self>, CredentialError> {
        match lock_file_waiting(&dir.join(VAULT_LOCK_FILENAME), wait) {
            Ok(file) => Ok(Some(Self { _file: file })),
            Err(FileLockError::Open(e)) => {
                warn!("source vault folder not locked ({e}); copying without its lock");
                Ok(None)
            }
            Err(FileLockError::Busy) => Err(CredentialError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "vault busy: another AeroFTP process held the source {} for over {}s",
                    VAULT_LOCK_FILENAME,
                    wait.as_secs()
                ),
            ))),
            Err(FileLockError::Lock(e)) => Err(CredentialError::Io(e)),
        }
    }
}

thread_local! {
    /// Vault guards this thread holds, for the lock order check.
    static VAULT_GUARDS_HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether this thread holds a vault guard. The keyring claim lock comes
/// before the vault lock (lock order) and is never taken under it.
fn vault_guard_held() -> bool {
    VAULT_GUARDS_HELD.with(|held| held.get() > 0)
}

impl Drop for VaultWriteGuard {
    fn drop(&mut self) {
        VAULT_GUARDS_HELD.with(|held| held.set(held.get().saturating_sub(1)));
    }
}

impl VaultWriteGuard {
    pub(crate) fn acquire(dir: &Path) -> Result<Self, CredentialError> {
        Self::acquire_waiting(dir, VAULT_LOCK_WAIT)
    }

    /// A free vault is taken at once. A busy one is waited for through
    /// [`off_async_worker`], so no writer, whichever path it comes from, holds
    /// a tokio worker while another process holds the vault.
    fn acquire_waiting(dir: &Path, wait: std::time::Duration) -> Result<Self, CredentialError> {
        debug_assert!(
            !vault_cache_held(),
            "vault lock waited for while VAULT_CACHE is held (lock order)"
        );
        match Self::acquire_within(dir, std::time::Duration::ZERO) {
            Err(CredentialError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                off_async_worker(|| Self::acquire_within(dir, wait))
            }
            taken => taken,
        }
    }

    /// One deadline covers both locks: time spent waiting for another writer of
    /// this process is taken from the wait for the file lock, so writes queued
    /// behind a busy vault each fail after `wait`, not after their sum.
    fn acquire_within(dir: &Path, wait: std::time::Duration) -> Result<Self, CredentialError> {
        let deadline = std::time::Instant::now() + wait;
        let busy = |holder: &str| {
            CredentialError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "vault busy: {holder} held {} for over {}s",
                    VAULT_LOCK_FILENAME,
                    wait.as_secs()
                ),
            ))
        };
        let thread = loop {
            match VAULT_WRITE_LOCK.try_lock() {
                Ok(thread) => break thread,
                Err(std::sync::TryLockError::WouldBlock)
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err(busy("another writer of this process"))
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(CredentialError::Encryption(
                        "vault write lock poisoned".to_string(),
                    ))
                }
            }
        };
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let file =
            lock_file_waiting(&dir.join(VAULT_LOCK_FILENAME), left).map_err(|e| match e {
                FileLockError::Busy => busy("another AeroFTP process"),
                FileLockError::Open(e) | FileLockError::Lock(e) => CredentialError::Io(e),
            })?;
        let guard = Self {
            dir: dir.to_path_buf(),
            _file: file,
            _thread: thread,
        };
        VAULT_GUARDS_HELD.with(|held| held.set(held.get() + 1));
        guard.remove_orphan_temporaries();
        Ok(guard)
    }

    /// A writer that died between writing its temporary and renaming it left
    /// the temporary behind. Under the lock nobody else is writing one, so
    /// every name of the writers' exact pattern is an orphan.
    fn remove_orphan_temporaries(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(is_vault_temporary) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn covers(&self, path: &Path) -> Result<(), CredentialError> {
        if path.parent() == Some(self.dir.as_path()) {
            Ok(())
        } else {
            Err(CredentialError::Io(std::io::Error::other(
                "vault write outside the locked config folder",
            )))
        }
    }
}

/// `<vault file>.<pid>.<16 hex>.tmp`: unique per write, so two writers never
/// share a temporary and vault.key and vault.db never collide.
fn vault_temporary(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let unique = hex::encode(crate::crypto::random_bytes(8));
    path.with_file_name(format!("{name}.{}.{unique}.tmp", std::process::id()))
}

/// Run a vault write from async code without holding up a tokio worker while
/// it waits for another process's `vault.db.lock`: on a multi-threaded runtime
/// the worker hands its other tasks to the pool for the duration
/// ([`tokio::task::block_in_place`]). The write itself is not moved or
/// detached, so a short-lived CLI never exits before a rotated token is
/// saved. Off a runtime or on a current-thread runtime it runs inline.
/// Token refreshes inside providers write through this: several processes
/// refreshing at once is where the lock is contended.
pub(crate) fn off_async_worker<T>(write: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                #[cfg(test)]
                let _off = off_worker_probe::Off::enter();
                write()
            })
        }
        _ => write(),
    }
}

/// Mark a function that reads the partition database or the vault, or takes
/// a lock held across them, as one that must not run on an async worker. In
/// tests a call made on a multi-thread runtime outside [`off_async_worker`]
/// is recorded ([`off_worker_probe::take`]); elsewhere it does nothing.
#[inline]
pub(crate) fn expect_off_worker(_what: &'static str) {
    #[cfg(test)]
    off_worker_probe::check(_what);
}

/// What [`expect_off_worker`] records, in tests.
#[cfg(test)]
pub(crate) mod off_worker_probe {
    use std::cell::Cell;
    use std::sync::Mutex;

    thread_local! {
        static OFF: Cell<bool> = const { Cell::new(false) };
    }

    static ON_WORKER: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    /// This thread runs a closure handed to `off_async_worker` while held.
    pub(super) struct Off(bool);

    impl Off {
        pub(super) fn enter() -> Self {
            Self(OFF.with(|off| off.replace(true)))
        }
    }

    impl Drop for Off {
        fn drop(&mut self) {
            OFF.with(|off| off.set(self.0));
        }
    }

    pub(super) fn check(what: &'static str) {
        let on_runtime = tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        });
        if on_runtime && !OFF.with(Cell::get) {
            ON_WORKER
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(what);
        }
    }

    /// What ran on an async worker since the last call, and forget it.
    pub(crate) fn take() -> Vec<&'static str> {
        std::mem::take(&mut *ON_WORKER.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The lock file or a writer's temporary: files no copy or import carries.
pub(crate) fn is_vault_lock_or_temporary(name: &str) -> bool {
    name == VAULT_LOCK_FILENAME || is_vault_temporary(name)
}

fn is_vault_temporary(name: &str) -> bool {
    [VAULT_FILENAME, VAULTKEY_FILENAME].iter().any(|base| {
        name.strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(".tmp"))
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(pid, unique)| {
                !pid.is_empty()
                    && pid.bytes().all(|b| b.is_ascii_digit())
                    && unique.len() == 16
                    && unique.bytes().all(|b| b.is_ascii_hexdigit())
            })
    })
}

/// Atomic write via a unique temporary and rename, under `guard`, with the
/// Windows fallback for a destination a concurrent reader holds open.
fn write_atomically(
    path: &Path,
    data: &[u8],
    guard: &VaultWriteGuard,
) -> Result<(), CredentialError> {
    guard.covers(path)?;
    let tmp_path = vault_temporary(path);
    let result = write_and_rename(&tmp_path, path, data);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result?;
    // fsync the final file
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.sync_all();
    }
    // fsync parent directory (Unix only: Windows doesn't support opening dirs as files)
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    // The rename above committed the file, and its permissions came with the
    // temporary: a failure here must not report the write as undone, or a
    // caller would give back a keyring account vault.key already names.
    if let Err(e) = secure_vault_file(path) {
        warn!("vault file written, permissions not reapplied: {e}");
    }
    Ok(())
}

/// [`ensure_secure_permissions`] for a vault file. Tests make it fail for one
/// file name, to check what a failure before and after the rename does.
fn secure_vault_file(path: &Path) -> Result<(), CredentialError> {
    #[cfg(test)]
    if SECURE_FAILS_FOR.with(|name| {
        name.borrow()
            .as_deref()
            .is_some_and(|name| path.file_name().and_then(|n| n.to_str()) == Some(name))
    }) {
        return Err(CredentialError::Io(std::io::Error::other(
            "permissions refused (test)",
        )));
    }
    ensure_secure_permissions(path)
}

#[cfg(test)]
thread_local! {
    /// A vault file name whose permissions [`secure_vault_file`] refuses.
    static SECURE_FAILS_FOR: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    /// An account name whose [`CredentialStore::store`] and
    /// [`CredentialStore::store_entries`] refuse, to prove a multi-key update
    /// cannot be split into separate writes.
    static STORE_FAILS_FOR: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether tests refuse a store of `account` (see [`STORE_FAILS_FOR`]).
#[cfg(test)]
fn store_fails_for(account: &str) -> bool {
    STORE_FAILS_FOR.with(|name| name.borrow().as_deref().is_some_and(|name| name == account))
}

/// Refuse stores of `account` on this thread until [`allow_store_for_test`].
#[cfg(test)]
pub(crate) fn refuse_store_for_test(account: &str) {
    STORE_FAILS_FOR.with(|name| *name.borrow_mut() = Some(account.to_string()));
}

/// Lift a [`refuse_store_for_test`] refusal on this thread.
#[cfg(test)]
pub(crate) fn allow_store_for_test() {
    STORE_FAILS_FOR.with(|name| *name.borrow_mut() = None);
}

fn write_and_rename(tmp_path: &Path, path: &Path, data: &[u8]) -> Result<(), CredentialError> {
    std::fs::write(tmp_path, data)?;
    // Before the rename, so the file is never visible with wider permissions
    // and a failure leaves the target as it was.
    secure_vault_file(tmp_path)?;
    // fsync temp file before rename
    if let Ok(f) = std::fs::File::open(tmp_path) {
        let _ = f.sync_all();
    }
    // Rename temp → target. On Windows, rename can fail if the destination is
    // held open by a concurrent reader (readers take no lock). Fallback: remove
    // destination first, then retry rename; last resort: direct write.
    if std::fs::rename(tmp_path, path).is_err() {
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(path);
            if std::fs::rename(tmp_path, path).is_err() {
                // Last resort: direct write (non-atomic but functional)
                std::fs::write(path, data)?;
                let _ = std::fs::remove_file(tmp_path);
            }
        }
        #[cfg(not(windows))]
        {
            // On Unix rename is atomic even if destination exists: this shouldn't fail
            return Err(CredentialError::Io(std::io::Error::other(format!(
                "{} rename failed",
                path.file_name().unwrap_or_default().to_string_lossy()
            ))));
        }
    }
    Ok(())
}

/// Lock `path` exclusively, waiting up to `wait` for another holder. The OS
/// releases the lock when its holder exits, so a crash leaves nothing stale.
fn acquire_claim_lock(path: &Path, wait: std::time::Duration) -> Result<ClaimLock, String> {
    debug_assert!(
        !vault_guard_held(),
        "keyring claim lock taken under the vault lock (lock order)"
    );
    // A free lock is taken at once; a busy one is waited for off the async
    // workers, as for the vault lock.
    let held = match lock_file_waiting(path, std::time::Duration::ZERO) {
        Err(FileLockError::Busy) => off_async_worker(|| lock_file_waiting(path, wait)),
        taken => taken,
    };
    match held {
        Ok(held) => Ok(ClaimLock {
            _guard: Box::new(held),
        }),
        Err(FileLockError::Open(e)) => Err(format!(
            "cannot open the keyring lock {}: {}",
            path.display(),
            e
        )),
        Err(FileLockError::Busy) => Err(format!(
            "another AeroFTP process held the keyring lock {} for over {}s",
            path.display(),
            wait.as_secs()
        )),
        Err(FileLockError::Lock(e)) => Err(format!("cannot lock {}: {}", path.display(), e)),
    }
}

/// The OS credential manager, under `KEYRING_SERVICE`.
struct OsKeyring;

impl PassphraseSlots for OsKeyring {
    fn read(&self, account: &str) -> SlotContent {
        let entry = match keyring::Entry::new(KEYRING_SERVICE, account) {
            Ok(entry) => entry,
            Err(e) => return SlotContent::Unreadable(e.to_string()),
        };
        match entry.get_password() {
            Ok(value) => SlotContent::Holds(Zeroizing::new(value)),
            Err(keyring::Error::NoEntry) => SlotContent::Empty,
            Err(e) => SlotContent::Unreadable(e.to_string()),
        }
    }

    fn write(&self, account: &str, encoded: &str) -> Result<(), String> {
        keyring::Entry::new(KEYRING_SERVICE, account)
            .and_then(|entry| entry.set_password(encoded))
            .map_err(|e| e.to_string())
    }

    fn delete(&self, account: &str) {
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, account) {
            let _ = entry.delete_credential();
        }
    }

    fn lock(&self) -> Result<ClaimLock, String> {
        acquire_claim_lock(&claim_lock_path()?, CLAIM_LOCK_WAIT)
    }
}

/// A keyring that is read and never changed, for an opening that leaves
/// everything as it finds it.
struct ReadOnlySlots<'a>(&'a dyn PassphraseSlots);

impl PassphraseSlots for ReadOnlySlots<'_> {
    fn read(&self, account: &str) -> SlotContent {
        self.0.read(account)
    }

    fn write(&self, _account: &str, _encoded: &str) -> Result<(), String> {
        Err("the keyring is only read here".to_string())
    }

    fn delete(&self, _account: &str) {}

    /// Refused: the lock is only taken to change an account.
    fn lock(&self) -> Result<ClaimLock, String> {
        Err("the keyring is only read here".to_string())
    }
}

/// A named account is this install's default account plus a random suffix, so
/// it stays grouped with the others in the keyring and passes this check when
/// read back from vault.key.
fn is_named_slot_account(account: &str) -> bool {
    account.starts_with("vault-passphrase-")
        && account.len() <= 96
        && account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Decode a base64 keyring value into a passphrase, refusing any other length.
fn decode_passphrase(encoded: &str) -> Result<[u8; PASSPHRASE_LEN], CredentialError> {
    let mut decoded = BASE64
        .decode(encoded.as_bytes())
        .map_err(|e| CredentialError::Encryption(format!("Invalid keyring payload: {}", e)))?;
    if decoded.len() != PASSPHRASE_LEN {
        decoded.zeroize();
        return Err(CredentialError::InvalidKeyFile);
    }
    let mut passphrase = [0u8; PASSPHRASE_LEN];
    passphrase.copy_from_slice(&decoded);
    decoded.zeroize();
    Ok(passphrase)
}

/// Read and decode the passphrase held by `account`. An empty or unreadable
/// account is an error, worded as before for `keystore status`.
fn load_passphrase_from_slot(
    slots: &dyn PassphraseSlots,
    account: &str,
) -> Result<[u8; PASSPHRASE_LEN], CredentialError> {
    match slots.read(account) {
        SlotContent::Holds(encoded) => decode_passphrase(&encoded),
        SlotContent::Empty => Err(CredentialError::Encryption(
            "Vault key missing from system keyring: no entry".to_string(),
        )),
        SlotContent::Unreadable(e) => Err(CredentialError::Encryption(format!(
            "Vault key missing from system keyring: {}",
            e
        ))),
    }
}

/// Load the passphrase of a vault whose key lives in `slot`. `default_account`
/// is this install's default account and `native_account` the shared native
/// one, passed in so the rules can be tested without the real keyring.
fn load_passphrase_in(
    slots: &dyn PassphraseSlots,
    slot: &KeyringSlot,
    default_account: &str,
    native_account: Option<&str>,
) -> Result<[u8; PASSPHRASE_LEN], CredentialError> {
    let account = match slot {
        KeyringSlot::Named(account) => return load_passphrase_from_slot(slots, account),
        KeyringSlot::Default => default_account,
    };
    match load_passphrase_from_slot(slots, account) {
        Ok(p) => Ok(p),
        Err(primary_err) => {
            // Migration for a Flatpak/Snap install created BEFORE per-scope slots
            // existed: its passphrase is still in the shared native slot. Read it
            // (reading never corrupts anything) and adopt it into this scope's own
            // slot, but only when that slot is empty, so subsequent loads are
            // isolated. We never WRITE the native slot from a sandbox. Without the
            // lock the adoption waits for a later load.
            if let Some(native) = native_account.filter(|native| *native != account) {
                if let Ok(p) = load_passphrase_from_slot(slots, native) {
                    if let Ok(_lock) = slots.lock() {
                        if matches!(slots.read(account), SlotContent::Empty) {
                            let encoded = Zeroizing::new(BASE64.encode(p));
                            let _ = slots.write(account, &encoded);
                        }
                    }
                    return Ok(p);
                }
            }
            Err(primary_err)
        }
    }
}

/// Give a new keyring-backed vault an account of its own and store its
/// passphrase there. The default account is used only when it is empty. A
/// default account holding anything belongs to another vault, which would be
/// locked for good if it were overwritten, and is not adopted even when it
/// holds this same passphrase: two vault.key files naming one account would
/// let either one's release clear the other's key. The new vault takes a named
/// account instead and records it in vault.key. The whole claim runs under
/// the keyring lock; without it the claim fails and the caller keeps the key
/// on disk, as for a missing keyring.
///
/// Against the OS keyring `default_account` is always `keyring_account()`,
/// THIS scope's account: a Flatpak/Snap must never write the native slot,
/// which is what corrupted a native vault when a sandboxed install
/// initialised a fresh vault over the shared slot.
fn claim_slot_in(
    slots: &dyn PassphraseSlots,
    default_account: &str,
    passphrase: &[u8; PASSPHRASE_LEN],
) -> Result<KeyringSlot, CredentialError> {
    let _lock = slots.lock().map_err(|e| {
        CredentialError::Encryption(format!(
            "Failed to write vault key to system keyring: {}",
            e
        ))
    })?;
    let encoded = Zeroizing::new(BASE64.encode(passphrase));
    let write_checked = |account: &str| -> Result<(), CredentialError> {
        slots.write(account, &encoded).map_err(|e| {
            CredentialError::Encryption(format!(
                "Failed to write vault key to system keyring: {}",
                e
            ))
        })?;
        match slots.read(account) {
            SlotContent::Holds(stored) if *stored == *encoded => Ok(()),
            _ => Err(CredentialError::Encryption(
                "Failed to write vault key to system keyring: the entry did not read back"
                    .to_string(),
            )),
        }
    };

    match slots.read(default_account) {
        SlotContent::Empty => {
            write_checked(default_account)?;
            return Ok(KeyringSlot::Default);
        }
        SlotContent::Holds(_) => {
            info!("Keyring account {default_account} holds another vault's key; using a named account");
        }
        SlotContent::Unreadable(e) => {
            warn!("Keyring account {default_account} could not be read ({e}); not writing it");
        }
    }

    for _ in 0..4 {
        let account = format!(
            "{default_account}-{}",
            hex::encode(crate::crypto::random_bytes(8))
        );
        if matches!(slots.read(&account), SlotContent::Empty) {
            write_checked(&account)?;
            return Ok(KeyringSlot::Named(account));
        }
    }
    Err(CredentialError::Encryption(
        "Failed to write vault key to system keyring: no free account".to_string(),
    ))
}

/// Remove a vault's passphrase from its account, only when the account still
/// holds exactly that passphrase: whatever else is there belongs to another
/// vault. A byte copy of this vault made outside AeroFTP (a backup of the data
/// folder) carries the same vault.key and the same key, so nothing on disk can
/// tell it apart from this vault, and it loses its key here too; before this
/// check the account was cleared whatever it held. When the keyring lock
/// cannot be had the account is still cleared: a key left next to a
/// master-password vault would open it without the password.
fn release_slot_in(slots: &dyn PassphraseSlots, account: &str, passphrase: &[u8; PASSPHRASE_LEN]) {
    let _lock = match slots.lock() {
        Ok(lock) => Some(lock),
        Err(e) => {
            warn!("Clearing keyring account {account} without the keyring lock: {e}");
            None
        }
    };
    let encoded = Zeroizing::new(BASE64.encode(passphrase));
    if let SlotContent::Holds(stored) = slots.read(account) {
        if *stored == *encoded {
            slots.delete(account);
        }
    }
}

/// The native default account a Flatpak or Snap install created before
/// per-scope accounts may still find its key in; `None` for other installs.
fn native_account_for_migration() -> Option<&'static str> {
    matches!(keyring_scope(), KeyringScope::Flatpak | KeyringScope::Snap)
        .then(|| keyring_account_for(KeyringScope::Native, cfg!(debug_assertions)))
}

/// [`load_passphrase_in`] against the OS keyring, for this install.
fn load_passphrase_from_keyring(
    slot: &KeyringSlot,
) -> Result<[u8; PASSPHRASE_LEN], CredentialError> {
    load_passphrase_in(
        &OsKeyring,
        slot,
        keyring_account(),
        native_account_for_migration(),
    )
}

// ============ Credential Store ============

/// What [`CredentialStore::migrate_legacy_key_in`] did with a LegacyAuto vault.key.
enum LegacyKeyMigration {
    /// vault.key now names a keyring account: the bytes written.
    Migrated(Vec<u8>),
    /// vault.key stays on disk (no keyring, vault busy, write failed).
    Kept,
    /// vault.key was changed by another process meanwhile; nothing written.
    Changed,
}

pub struct CredentialStore {
    vault_path: PathBuf,
    vault_key: [u8; 32],
    /// The vault generation a [`Self::reopen`] captured:
    /// [`Self::store_entry`] refuses the write once the vault was locked or
    /// reopened since then, so a deferred write cannot outlive the
    /// authorization it was made under (review on #1712). `None` for the
    /// cache handle itself and for `from_verified_key` scoped stores,
    /// which name no generation.
    vault_generation: Option<u64>,
    /// The vault generation the cache held when [`Self::from_cache`] took
    /// this handle, read under the cache lock: the session the handle
    /// belongs to. [`Self::reopen`] binds to it, never to the generation of
    /// the moment it is called, so a lock and unlock with the same key
    /// between the two cannot lend the new session to a write the old one
    /// authorized (review on #1712, M14). `None` for `from_verified_key`
    /// scoped stores, which no session cached.
    origin_generation: Option<u64>,
}

/// Read-only health snapshot of the credential vault, produced by
/// [`CredentialStore::health`] for the `keystore status` CLI command.
#[derive(Debug, Clone)]
pub struct VaultHealth {
    /// On-disk key mode: `auto-keyring` | `master` | `legacy-auto` | `absent` | `unreadable`.
    pub mode: String,
    /// Whether `vault.db` exists on disk.
    pub vault_db_present: bool,
    /// Whether the vault can actually be opened with the available key material
    /// right now (without prompting for a master password).
    pub unlockable: bool,
    /// Whether the vault is healthy but locked behind a master password that was
    /// not supplied (master mode without `AEROFTP_MASTER_PASSWORD`). This is a
    /// distinct state from a genuinely broken/unopenable vault: it is not an
    /// error, it just needs a password. `keystore status` maps it to exit code 2.
    pub needs_password: bool,
    /// Human-readable explanation / next step.
    pub detail: String,
}

/// GAP-E01: Zeroize vault key on drop to prevent key material lingering in memory
impl Drop for CredentialStore {
    fn drop(&mut self) {
        self.vault_key.zeroize();
    }
}

impl CredentialStore {
    // ---- Initialization ----
    pub const INIT_MASTER_PASSWORD_SETUP_REQUIRED: &'static str = "MASTER_PASSWORD_SETUP_REQUIRED";
    pub const INIT_TOTP_REQUIRED: &'static str = "2FA_REQUIRED";

    /// VER-005: File-based lock to prevent concurrent vault creation (CLI+GUI TOCTOU).
    /// Uses `create_new(true)` as an atomic mutex. Stale locks (>30s) are auto-removed.
    const VAULT_INIT_LOCK_FILENAME: &'static str = ".vault.lock";
    const VAULT_INIT_LOCK_STALE_SECS: u64 = 30;
    const VAULT_INIT_LOCK_RETRY_MS: u64 = 200;
    const VAULT_INIT_LOCK_MAX_RETRIES: u32 = 20; // 20 * 200ms = 4s max wait

    /// Acquire a file-based init lock. Returns the lock file path on success.
    fn acquire_init_lock() -> Result<PathBuf, CredentialError> {
        let dir = config_dir()?;
        let lock_path = dir.join(Self::VAULT_INIT_LOCK_FILENAME);

        for attempt in 0..Self::VAULT_INIT_LOCK_MAX_RETRIES {
            // Try atomic creation: fails if file already exists
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(_file) => {
                    return Ok(lock_path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Lock file exists: check if stale
                    if let Ok(metadata) = std::fs::metadata(&lock_path) {
                        if let Ok(modified) = metadata.modified() {
                            if let Ok(elapsed) = modified.elapsed() {
                                if elapsed.as_secs() > Self::VAULT_INIT_LOCK_STALE_SECS {
                                    warn!(
                                        "Removing stale vault init lock ({}s old)",
                                        elapsed.as_secs()
                                    );
                                    let _ = std::fs::remove_file(&lock_path);
                                    // Retry immediately after removing stale lock
                                    continue;
                                }
                            }
                        }
                    }
                    // Lock is held by another process: wait and retry
                    if attempt < Self::VAULT_INIT_LOCK_MAX_RETRIES - 1 {
                        std::thread::sleep(std::time::Duration::from_millis(
                            Self::VAULT_INIT_LOCK_RETRY_MS,
                        ));
                    }
                }
                Err(e) => return Err(CredentialError::Io(e)),
            }
        }

        Err(CredentialError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Failed to acquire vault init lock after maximum retries",
        )))
    }

    /// Release the file-based init lock
    fn release_init_lock(lock_path: &Path) {
        let _ = std::fs::remove_file(lock_path);
    }

    /// Read a master password supplied for headless/CLI operation via the
    /// `AEROFTP_MASTER_PASSWORD` environment variable.
    ///
    /// The default keyring account is an OS-global string (`com.aeroftp.AeroFTP`
    /// / `vault-passphrase`) that is NOT scoped to `XDG_CONFIG_HOME`, so a fresh
    /// keyring-backed vault in an isolated or disposable config dir meets the
    /// account of the real vault on the same machine. `first_run_init` never
    /// overwrites an account that holds a value (see `claim_slot_in`); when this
    /// env var is present on a FRESH vault, `init()` goes further and bootstraps
    /// in master mode, so the keyring is not touched at all.
    fn master_password_from_env() -> Option<Zeroizing<String>> {
        match std::env::var("AEROFTP_MASTER_PASSWORD") {
            Ok(v) if !v.is_empty() => Some(Zeroizing::new(v)),
            _ => None,
        }
    }

    /// Initialize the credential store at app startup.
    /// Returns "OK" if vault is open, "MASTER_PASSWORD_REQUIRED" if locked.
    pub fn init() -> Result<String, CredentialError> {
        // Once more when vault.key changed under this process while it opened
        // the vault (another process enabled a master password, reset the
        // vault): the second attempt reads what is there now.
        match Self::init_attempt() {
            Err(error) if Self::is_key_changed(&error) => Self::init_attempt(),
            other => other,
        }
    }

    fn key_changed() -> CredentialError {
        CredentialError::Encryption(VAULT_KEY_CHANGED.to_string())
    }

    fn is_key_changed(error: &CredentialError) -> bool {
        matches!(error, CredentialError::Encryption(message) if message == VAULT_KEY_CHANGED)
    }

    fn init_attempt() -> Result<String, CredentialError> {
        if !VaultKeyFile::exists() {
            // VER-005: Acquire file lock to prevent concurrent CLI+GUI vault creation
            let lock_path = Self::acquire_init_lock()?;
            let init_result = if !VaultKeyFile::exists() {
                // Double-check after acquiring lock (another process may have created it).
                // When AEROFTP_MASTER_PASSWORD is set (headless / CLI / disposable
                // vault), bootstrap in master mode and leave the keyring alone.
                // Without it, first_run_init takes a keyring account that is free.
                match Self::master_password_from_env() {
                    Some(master) => Self::bootstrap_master_password(&master),
                    None => Self::first_run_init(),
                }
            } else {
                Ok(())
            };
            Self::release_init_lock(&lock_path);

            match init_result {
                Ok(()) => {}
                Err(CredentialError::Encryption(_)) if !VaultKeyFile::exists() => {
                    return Ok(Self::INIT_MASTER_PASSWORD_SETUP_REQUIRED.to_string());
                }
                Err(error) => return Err(error),
            }

            // If another process created the vault while we waited, fall through
            // to the normal open path below. If we created it, first_run_init
            // already cached the key, so return OK.
            if Self::from_cache().is_some() {
                return Ok("OK".to_string());
            }
        }

        let key_file = VaultKeyFile::read()?;
        match &key_file.mode {
            VaultKeyMode::LegacyAuto { passphrase } => {
                // Best-effort migration to the OS keyring. On a portable or
                // locked-down Windows box the keyring can be persistently
                // unavailable; in that case we must NOT fail closed (issue #334
                // follow-up) but keep the on-disk LegacyAuto key so the vault
                // still re-opens on every launch.
                let migration = Self::migrate_legacy_key_in(
                    &OsKeyring,
                    keyring_account(),
                    &config_dir()?,
                    &key_file,
                    passphrase,
                )?;
                // The vault.key this passphrase now opens through.
                let key_bytes = match migration {
                    // Another process replaced vault.key (a master password
                    // enabled, say) while this one waited: `init` opens what is
                    // there now.
                    LegacyKeyMigration::Changed => return Err(Self::key_changed()),
                    LegacyKeyMigration::Migrated(written) => written,
                    LegacyKeyMigration::Kept => key_file.to_bytes(),
                };

                let passphrase = Zeroizing::new(*passphrase);
                let vault_key = crate::crypto::derive_from_passphrase(&passphrase[..]);
                let vault_path = Self::vault_path()?;

                // If vault.db doesn't exist yet (shouldn't happen but be safe), create it
                Self::create_empty_vault_if_absent(&vault_path, &vault_key, Some(&key_bytes))?;

                Self::open_unless_second_factor(vault_path, vault_key)
            }
            VaultKeyMode::AutoKeyring { .. } => {
                let (vault_path, vault_key) = Self::verify_auto_keyring()?;
                Self::open_unless_second_factor(vault_path, vault_key)
            }
            VaultKeyMode::Master { .. } => Ok("MASTER_PASSWORD_REQUIRED".to_string()),
        }
    }

    /// Open the vault with a key that is already verified, unless it asks for
    /// a second factor first.
    fn open_unless_second_factor(
        vault_path: PathBuf,
        mut vault_key: [u8; 32],
    ) -> Result<String, CredentialError> {
        if Self::totp_secret_with_key(&vault_path, &vault_key)?
            .as_deref()
            .is_some_and(|secret| !secret.is_empty())
        {
            vault_key.zeroize();
            return Ok(Self::INIT_TOTP_REQUIRED.to_string());
        }
        Self::open_and_cache(vault_path, vault_key)?;
        Ok("OK".to_string())
    }

    /// [`Self::init`] for a command that only reads. It returns the same
    /// statuses and leaves vault.key, vault.db and the keyring as they are: no
    /// vault is created, and a key still in vault.key is used from there and
    /// moved to the keyring by the next ordinary opening.
    pub fn init_to_read() -> Result<String, CredentialError> {
        if let VaultKeyMode::Master { .. } = VaultKeyFile::read()?.mode {
            return Ok("MASTER_PASSWORD_REQUIRED".to_string());
        }
        let (vault_path, vault_key) = Self::verify_auto_to_read()?;
        Self::open_unless_second_factor(vault_path, vault_key)
    }

    /// [`Self::verify_auto_keyring`], changing nothing.
    fn verify_auto_to_read() -> Result<(PathBuf, [u8; 32]), CredentialError> {
        Self::verify_auto_to_read_in(
            &OsKeyring,
            keyring_account(),
            native_account_for_migration(),
            &config_dir()?,
        )
    }

    fn verify_auto_to_read_in(
        slots: &dyn PassphraseSlots,
        default_account: &str,
        native_account: Option<&str>,
        dir: &Path,
    ) -> Result<(PathBuf, [u8; 32]), CredentialError> {
        let (vault_key, _) =
            Self::auto_vault_key_in(&ReadOnlySlots(slots), default_account, native_account, dir)?;
        let vault_path = dir.join(VAULT_FILENAME);
        Self::verify_vault_key(&vault_path, &vault_key)?;
        Ok((vault_path, vault_key))
    }

    /// Verify the keyring-backed vault and return key material without caching it.
    /// The passphrase is read from the account vault.key names, or from this
    /// install's default account when vault.key names none.
    pub fn verify_auto_keyring() -> Result<(PathBuf, [u8; 32]), CredentialError> {
        Self::verify_auto_keyring_in(
            &OsKeyring,
            keyring_account(),
            native_account_for_migration(),
            &config_dir()?,
        )
    }

    /// [`Self::verify_auto_keyring`] for the config folder `dir`, against `slots`.
    fn verify_auto_keyring_in(
        slots: &dyn PassphraseSlots,
        default_account: &str,
        native_account: Option<&str>,
        dir: &Path,
    ) -> Result<(PathBuf, [u8; 32]), CredentialError> {
        let (vault_key, key_bytes) =
            Self::auto_vault_key_in(slots, default_account, native_account, dir)?;
        let vault_path = dir.join(VAULT_FILENAME);
        Self::create_empty_vault_if_absent(&vault_path, &vault_key, key_bytes.as_deref())?;

        Self::verify_vault_key(&vault_path, &vault_key)?;
        Ok((vault_path, vault_key))
    }

    /// The key a vault without a master password opens with, and the bytes of
    /// the vault.key it came from (`None`: none was readable).
    fn auto_vault_key_in(
        slots: &dyn PassphraseSlots,
        default_account: &str,
        native_account: Option<&str>,
        dir: &Path,
    ) -> Result<([u8; 32], Option<Vec<u8>>), CredentialError> {
        let key_file = VaultKeyFile::read_in(dir).ok();
        let key_bytes = key_file.as_ref().map(VaultKeyFile::to_bytes);
        // The passphrase this vault.key opens with. A master-password file
        // here means another process changed the mode since the caller read
        // vault.key: the keyring account may still hold the old passphrase,
        // which would create a database the master key cannot open.
        let mut passphrase = match key_file.map(|file| file.mode) {
            Some(VaultKeyMode::AutoKeyring { slot }) => {
                load_passphrase_in(slots, &slot, default_account, native_account)?
            }
            Some(VaultKeyMode::LegacyAuto { passphrase }) => passphrase,
            Some(VaultKeyMode::Master { .. }) => return Err(Self::key_changed()),
            None => load_passphrase_in(
                slots,
                &KeyringSlot::Default,
                default_account,
                native_account,
            )?,
        };
        let vault_key = crate::crypto::derive_from_passphrase(&passphrase);
        passphrase.zeroize();
        Ok((vault_key, key_bytes))
    }

    pub fn unlock_auto_keyring_with_totp(totp_code: Option<&str>) -> Result<(), CredentialError> {
        let (vault_path, mut vault_key) = Self::verify_auto_keyring()?;
        if let Some(secret) = Self::totp_secret_with_key(&vault_path, &vault_key)?
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            let code = match totp_code.map(str::trim).filter(|c| !c.is_empty()) {
                Some(c) => c,
                None => {
                    vault_key.zeroize();
                    return Err(CredentialError::TotpRequired);
                }
            };
            let scoped_store = Self::from_verified_key(&vault_path, &vault_key);
            match crate::totp::verify_code_against_secret_with_store(&scoped_store, secret, code) {
                Ok(true) => {}
                _ => {
                    vault_key.zeroize();
                    return Err(CredentialError::TotpInvalid);
                }
            }
        }

        Self::open_and_cache(vault_path, vault_key)
    }

    /// Move a LegacyAuto vault.key into a keyring account, best effort. The
    /// account is claimed before the vault lock (lock order), so vault.key is
    /// read again under the lock: if another process changed it meanwhile,
    /// nothing is written and the claim is undone. A lock or write that fails
    /// keeps the on-disk key, which still opens the vault, and gives the
    /// account back.
    fn migrate_legacy_key_in(
        slots: &dyn PassphraseSlots,
        default_account: &str,
        dir: &Path,
        key_file: &VaultKeyFile,
        passphrase: &[u8; PASSPHRASE_LEN],
    ) -> Result<LegacyKeyMigration, CredentialError> {
        let slot = match claim_slot_in(slots, default_account, passphrase) {
            Ok(slot) => slot,
            Err(e) => {
                warn!(
                    "OS keyring unavailable ({e}); keeping on-disk vault.key (portable/no-keyring mode)"
                );
                return Ok(LegacyKeyMigration::Kept);
            }
        };
        // Runs after the guard is dropped: the release takes the claim lock.
        let undo = || release_slot_in(slots, slot.account_or(default_account), passphrase);
        let guard = match VaultWriteGuard::acquire(dir) {
            Ok(guard) => guard,
            Err(e) => {
                undo();
                warn!("Vault busy ({e}); keeping on-disk vault.key until the next start");
                return Ok(LegacyKeyMigration::Kept);
            }
        };
        match VaultKeyFile::read_in(dir) {
            Ok(now) if now.to_bytes() == key_file.to_bytes() => {}
            Ok(_) => {
                drop(guard);
                undo();
                return Ok(LegacyKeyMigration::Changed);
            }
            Err(error) => {
                drop(guard);
                undo();
                return Err(error);
            }
        }
        let migrated = VaultKeyFile {
            mode: VaultKeyMode::AutoKeyring { slot: slot.clone() },
        };
        let written = migrated.write(&guard);
        drop(guard);
        match written {
            Ok(()) => {
                info!("Migrated on-disk vault.key passphrase to system keyring");
                Ok(LegacyKeyMigration::Migrated(migrated.to_bytes()))
            }
            Err(e) => {
                undo();
                warn!("Could not write vault.key ({e}); keeping on-disk vault.key");
                Ok(LegacyKeyMigration::Kept)
            }
        }
    }

    /// First run: generate random passphrase, store it in keyring, create vault.key + vault.db.
    fn first_run_init() -> Result<(), CredentialError> {
        // Ensure config directory exists with secure permissions
        let dir = config_dir()?;

        // Generate 64-byte random passphrase (512 bits of entropy)
        let mut passphrase_bytes = crate::crypto::random_bytes(PASSPHRASE_LEN);
        let mut passphrase = [0u8; PASSPHRASE_LEN];
        passphrase.copy_from_slice(&passphrase_bytes);
        // A2-03: Zeroize intermediate buffer immediately
        passphrase_bytes.zeroize();

        // Issue #334: keyring-failure on-disk fallback. On Windows portable (or a
        // locked / unavailable Credential Manager) there is no OS keyring to hold
        // the passphrase. Failing here left the vault uninitialized, so every
        // profile/credential write silently returned STORE_NOT_READY and nothing
        // persisted. Fall back to an on-disk LegacyAuto key (vault.key is
        // file-permission protected: unix 0600 / Windows ACL) so the portable
        // install is self-contained and profiles actually persist.
        let written = Self::first_run_write_in(&OsKeyring, keyring_account(), &dir, &passphrase);
        // A2-03: Zeroize passphrase after use
        passphrase.zeroize();
        let Some(vault_key) = written? else {
            // Another process created the vault: init opens it.
            return Ok(());
        };
        let vault_path = dir.join(VAULT_FILENAME);

        // Cache vault key in memory
        Self::open_and_cache(vault_path, vault_key)?;

        // Harden the entire config directory
        let _ = harden_config_directory();

        info!("Universal credential vault initialized (system keyring mode)");
        Ok(())
    }

    /// The writes of a first run into the config folder `dir`: claim a keyring
    /// account in `slots` for `passphrase` (or fall back to an on-disk key),
    /// then write vault.key and an empty vault.db. Returns the vault key, or
    /// `None` when another process created vault.key while this one waited (a
    /// master password set up from the GUI does not take the init lock): then
    /// nothing is written and the claim is undone.
    fn first_run_write_in(
        slots: &dyn PassphraseSlots,
        default_account: &str,
        dir: &Path,
        passphrase: &[u8; PASSPHRASE_LEN],
    ) -> Result<Option<[u8; 32]>, CredentialError> {
        let key_mode = match claim_slot_in(slots, default_account, passphrase) {
            Ok(slot) => VaultKeyMode::AutoKeyring { slot },
            Err(e) => {
                warn!(
                    "first_run_init: OS keyring unavailable ({e}); using on-disk vault.key fallback (portable/no-keyring mode)"
                );
                VaultKeyMode::LegacyAuto {
                    passphrase: *passphrase,
                }
            }
        };
        // vault.key and vault.db are written under one guard, so no other
        // process sees the new key beside the old database. It is dropped
        // before open_and_cache (lock order).
        let vault_key = crate::crypto::derive_from_passphrase(passphrase);
        let vault_path = dir.join(VAULT_FILENAME);
        let claimed_slot = match &key_mode {
            VaultKeyMode::AutoKeyring { slot } => Some(slot.clone()),
            _ => None,
        };
        let mut key_written = false;
        let written = VaultWriteGuard::acquire(dir).and_then(|guard| {
            // A vault.key file, not just any path: a folder there is no vault,
            // and the write below fails on it.
            if dir.join(VAULTKEY_FILENAME).is_file() {
                return Ok(false);
            }
            VaultKeyFile { mode: key_mode }.write(&guard)?;
            key_written = true;
            Self::create_empty_vault(&vault_path, &vault_key, &guard)?;
            Ok(true)
        });
        // Without vault.key nothing opens with this passphrase: give its keyring
        // account back (after the guard is gone: the release takes the claim
        // lock). Once vault.key names the account, the account keeps the
        // passphrase: the next start reads it and creates the missing vault.db
        // (verify_auto_keyring).
        let give_back = || {
            if let (Some(slot), false) = (&claimed_slot, key_written) {
                release_slot_in(slots, slot.account_or(default_account), passphrase);
            }
        };
        match written {
            Ok(true) => Ok(Some(vault_key)),
            Ok(false) => {
                give_back();
                info!("first_run_init: another process created the vault meanwhile");
                Ok(None)
            }
            Err(error) => {
                give_back();
                Err(error)
            }
        }
    }

    /// First run fallback when the system keyring is unavailable: bootstrap directly in master mode.
    pub fn bootstrap_master_password(password: &str) -> Result<(), CredentialError> {
        if password.len() < 8 {
            return Err(CredentialError::PasswordTooShort);
        }
        if VaultKeyFile::exists() {
            return Err(CredentialError::MasterAlreadySet);
        }

        let dir = config_dir()?;

        let mut passphrase_bytes = crate::crypto::random_bytes(PASSPHRASE_LEN);
        let mut passphrase = [0u8; PASSPHRASE_LEN];
        passphrase.copy_from_slice(&passphrase_bytes);
        passphrase_bytes.zeroize();

        let salt = crate::crypto::random_bytes(32);
        let mut salt_arr = [0u8; 32];
        salt_arr.copy_from_slice(&salt);

        let key = Zeroizing::new(
            crate::crypto::derive_key_strong(password, &salt)
                .map_err(CredentialError::Encryption)?,
        );

        let nonce_bytes = crate::crypto::random_bytes(12);
        let mut nonce_arr = [0u8; 12];
        nonce_arr.copy_from_slice(&nonce_bytes);

        let encrypted_passphrase = crate::crypto::encrypt_aes_gcm(&key, &nonce_arr, &passphrase)
            .map_err(CredentialError::Encryption)?;

        let vault_key = crate::crypto::derive_from_passphrase(&passphrase);
        let vault_path = dir.join(VAULT_FILENAME);
        {
            // One guard over both files; dropped before open_and_cache (lock order).
            let guard = VaultWriteGuard::acquire(&dir)?;
            if VaultKeyFile::exists() {
                passphrase.zeroize();
                return Err(CredentialError::MasterAlreadySet);
            }
            VaultKeyFile {
                mode: VaultKeyMode::Master {
                    salt: salt_arr,
                    nonce: nonce_arr,
                    encrypted_passphrase,
                },
            }
            .write(&guard)?;
            Self::create_empty_vault(&vault_path, &vault_key, &guard)?;
        }
        passphrase.zeroize();
        Self::open_and_cache(vault_path, vault_key)?;
        let _ = harden_config_directory();
        info!("Universal credential vault initialized (master password bootstrap mode)");
        Ok(())
    }

    /// Create vault.db when it does not exist yet. The check runs under the
    /// lock, so two processes opening a vault together never both create it.
    /// `key_file` is the vault.key `vault_key` came from (`None`: none was
    /// readable): if vault.key is another one now (a reset by another process
    /// that wrote its new key and stopped before its database), nothing is
    /// created, since that key would not open it, and the caller tries again.
    fn create_empty_vault_if_absent(
        path: &Path,
        vault_key: &[u8; 32],
        key_file: Option<&[u8]>,
    ) -> Result<(), CredentialError> {
        if path.exists() {
            return Ok(());
        }
        let dir = Self::lock_dir(path)?;
        let guard = VaultWriteGuard::acquire(dir)?;
        if path.exists() {
            return Ok(());
        }
        if VaultKeyFile::read_in(dir)
            .ok()
            .map(|now| now.to_bytes())
            .as_deref()
            != key_file
        {
            return Err(Self::key_changed());
        }
        Self::create_empty_vault(path, vault_key, &guard)
    }

    /// The config folder holding `path`, whose lock covers it.
    fn lock_dir(path: &Path) -> Result<&Path, CredentialError> {
        path.parent().ok_or_else(|| {
            CredentialError::Io(std::io::Error::other("vault path has no parent folder"))
        })
    }

    /// Create an empty vault.db with a verification token
    fn create_empty_vault(
        path: &Path,
        vault_key: &[u8; 32],
        guard: &VaultWriteGuard,
    ) -> Result<(), CredentialError> {
        let verify_nonce = crate::crypto::random_bytes(12);
        let verify_data =
            crate::crypto::encrypt_aes_gcm(vault_key, &verify_nonce, b"aeroftp_vault_v2_ok")
                .map_err(CredentialError::Encryption)?;

        let vault = VaultFile {
            version: 2,
            verify_nonce,
            verify_data,
            entries: HashMap::new(),
        };

        Self::write_vault(path, &vault, guard)?;
        Ok(())
    }

    /// Derive vault key from passphrase using HKDF-SHA256
    fn derive_vault_key(passphrase: &[u8; PASSPHRASE_LEN]) -> [u8; 32] {
        crate::crypto::derive_from_passphrase(passphrase)
    }

    /// Open vault.db and cache the key in memory
    fn verify_vault_key(vault_path: &Path, vault_key: &[u8; 32]) -> Result<(), CredentialError> {
        // Verify we can read and decrypt the vault
        let vault = Self::read_vault(vault_path)?;
        crate::crypto::decrypt_aes_gcm(vault_key, &vault.verify_nonce, &vault.verify_data)
            .map_err(|_| CredentialError::InvalidMasterPassword)?;
        Ok(())
    }

    /// A real empty vault at `path` for `vault_key`, with its verification
    /// token: tests open it with [`Self::from_verified_key`].
    #[cfg(test)]
    pub(crate) fn write_test_vault(path: &Path, vault_key: &[u8; 32]) {
        let guard = VaultWriteGuard::acquire(path.parent().unwrap()).unwrap();
        Self::create_empty_vault(path, vault_key, &guard).unwrap();
    }

    /// Refuse a write into a vault `vault_key` does not open: another process
    /// reset and re-initialised it after this handle cached its key, and an
    /// entry encrypted with the old key could never be read again. One AES-GCM
    /// decryption of the 19-byte token with the key already derived; no KDF.
    fn ensure_vault_opens_with(
        vault: &VaultFile,
        vault_key: &[u8; 32],
    ) -> Result<(), CredentialError> {
        crate::crypto::decrypt_aes_gcm(vault_key, &vault.verify_nonce, &vault.verify_data)
            .map(|_| ())
            .map_err(|_| {
                CredentialError::Encryption(
                    "the vault was replaced by another process; open it again".to_string(),
                )
            })
    }

    /// Open vault.db and cache the key in memory
    fn open_and_cache(vault_path: PathBuf, mut vault_key: [u8; 32]) -> Result<(), CredentialError> {
        Self::verify_vault_key(&vault_path, &vault_key)?;

        // Cache in static
        if let Ok(mut cache) = lock_vault_cache() {
            *cache = Some((vault_path, vault_key));
            VAULT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        vault_key.zeroize();
        info!("Credential vault opened and cached");
        Ok(())
    }

    // ---- Cache Management ----

    /// Get a store instance from cache (vault must be open)
    pub fn from_cache() -> Option<Self> {
        let cache = lock_vault_cache().ok()?;
        let (path, key) = cache.as_ref()?;
        Some(Self {
            vault_path: path.clone(),
            vault_key: *key,
            vault_generation: None,
            // Every move of the generation happens under the cache lock
            // held here, so this is the generation of the key just copied.
            origin_generation: Some(Self::cache_generation()),
        })
    }

    /// A second handle on the same open vault, for a write that runs on
    /// another thread (the Jianguoyun `dav` answer's record): its own key
    /// copy, wiped when it drops, bound to the vault generation of the
    /// session this handle came from (the one [`Self::from_cache`] read, or
    /// the one an earlier reopen bound), so a vault locked before the
    /// deferred write commits refuses it, even when it was unlocked again
    /// with the same key meanwhile. A scoped store that names no session
    /// binds to the generation of now.
    pub(crate) fn reopen(&self) -> Self {
        let generation = self
            .vault_generation
            .or(self.origin_generation)
            .unwrap_or_else(Self::cache_generation);
        Self {
            vault_path: self.vault_path.clone(),
            vault_key: self.vault_key,
            vault_generation: Some(generation),
            origin_generation: Some(generation),
        }
    }

    /// For a store [`Self::reopen`]ed for a deferred write: VAULT_CACHE,
    /// locked, once the generation the store is bound to is checked to be
    /// still the cache's, on the same vault; the caller keeps it through its
    /// commit, so a lock or a reopen of the vault cannot land mid-commit.
    /// `None` (nothing to hold) for a store bound to no generation.
    /// VAULT_CACHE is the innermost lock: take it last.
    fn authorized_cache(&self) -> Result<Option<VaultCacheLock>, CredentialError> {
        let Some(captured) = self.vault_generation else {
            return Ok(None);
        };
        let cache = lock_vault_cache().map_err(|_| {
            CredentialError::Encryption("the vault state could not be checked".to_string())
        })?;
        if !Self::bound_session_is_open(captured, &self.vault_path, &cache) {
            return Err(CredentialError::Encryption(
                DEFERRED_WRITE_REFUSED.to_string(),
            ));
        }
        Ok(Some(cache))
    }

    /// The one test every deferred write uses: a store bound to `captured` may
    /// act only while `cache` still holds the same vault at the same
    /// generation.
    fn bound_session_is_open(
        captured: u64,
        vault_path: &Path,
        cache: &Option<(std::path::PathBuf, [u8; 32])>,
    ) -> bool {
        Self::cache_generation() == captured
            && cache.as_ref().is_some_and(|(path, _)| path == vault_path)
    }

    /// Whether this store was [`Self::reopen`]ed for a deferred write and is
    /// bound to the vault session it was made in. Such a store runs no
    /// migration pass (`user_partitions::init_or_migrate_cli`): a pass reads
    /// and writes in many steps, and the session can end between any two of
    /// them (review on #1712).
    pub(crate) fn is_bound_to_session(&self) -> bool {
        self.vault_generation.is_some()
    }

    /// Run `commit` while this store's authorization holds
    /// ([`Self::authorized_cache`]): a deferred write that does not go
    /// through [`Self::store_entry`] (an account's profile list, committed
    /// to SQLite) is refused once the vault was locked or reopened since the
    /// store was bound, and the vault cannot lock mid-commit (review on
    /// #1712, M06 and M15). Take it after every other lock of the write
    /// (the profile list lock, the SQLite transaction), so a vault lock
    /// never waits for a write still queued on them.
    pub(crate) fn while_authorized<T>(
        &self,
        commit: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let _cache = self.authorized_cache().map_err(|e| e.to_string())?;
        commit()
    }

    pub(crate) fn cache_generation() -> u64 {
        VAULT_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Which vault is open, as a tag that says nothing of its key: the same
    /// before a lock and after the unlock of the same vault, another one for
    /// a vault replaced meanwhile. `None` while the vault is locked.
    pub(crate) fn cached_vault_tag() -> Option<[u8; 32]> {
        use hmac::{Hmac, Mac};
        let cache = lock_vault_cache().ok()?;
        let (path, key) = cache.as_ref()?;
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).ok()?;
        mac.update(b"aeroftp-open-vault-v1\0");
        mac.update(path.as_os_str().as_encoded_bytes());
        Some(mac.finalize().into_bytes().into())
    }

    /// Narrow GUI public-config transaction; cache/lock and vault write share a lifetime.
    /// The caller holds the claimed broker request and account transaction throughout.
    pub(crate) fn update_gui_config(
        generation: u64,
        account: &str,
        check: impl Fn() -> Result<(), String>,
        mutate: impl FnOnce(Option<serde_json::Value>) -> Result<serde_json::Value, String>,
    ) -> Result<serde_json::Value, String> {
        if !matches!(account, "config_app_settings" | "config_ai_settings") {
            return Err("invalid_args".into());
        }
        // The guard first, then VAULT_CACHE (lock order): waiting for another
        // process's vault.db.lock with the cache held would stall every
        // from_cache of this process for up to VAULT_LOCK_WAIT. The cache is
        // then held from the generation check through the write.
        let dir = {
            let cache = lock_vault_cache().map_err(|_| "locked")?;
            let (path, _) = cache.as_ref().ok_or("locked")?;
            Self::lock_dir(path)
                .map(Path::to_path_buf)
                .map_err(|_| "action_failed")?
        };
        let guard = VaultWriteGuard::acquire(&dir).map_err(|_| "action_failed")?;
        let cache = lock_vault_cache().map_err(|_| "locked")?;
        let (path, key) = cache.as_ref().ok_or("locked")?;
        if Self::cache_generation() != generation || guard.covers(path).is_err() {
            return Err("gui_scope_changed".into());
        }
        Self::update_gui_config_under(path, key, &guard, account, check, mutate)
    }

    /// [`Self::update_gui_config_under`] with its own guard, for tests that
    /// pass a vault and key instead of the cached ones.
    #[cfg(test)]
    fn update_gui_config_with_key(
        path: &Path,
        key: &[u8; 32],
        account: &str,
        check: impl Fn() -> Result<(), String>,
        mutate: impl FnOnce(Option<serde_json::Value>) -> Result<serde_json::Value, String>,
    ) -> Result<serde_json::Value, String> {
        let guard = Self::lock_dir(path)
            .and_then(VaultWriteGuard::acquire)
            .map_err(|_| "action_failed")?;
        Self::update_gui_config_under(path, key, &guard, account, check, mutate)
    }

    fn update_gui_config_under(
        path: &Path,
        key: &[u8; 32],
        guard: &VaultWriteGuard,
        account: &str,
        check: impl Fn() -> Result<(), String>,
        mutate: impl FnOnce(Option<serde_json::Value>) -> Result<serde_json::Value, String>,
    ) -> Result<serde_json::Value, String> {
        check()?;
        let mut vault = Self::read_vault(path).map_err(|_| "action_failed")?;
        Self::ensure_vault_opens_with(&vault, key).map_err(|_| "action_failed")?;
        let existing = match vault.entries.get(account) {
            Some(entry) => {
                let plaintext = Zeroizing::new(
                    crate::crypto::decrypt_aes_gcm(key, &entry.nonce, &entry.data)
                        .map_err(|_| "action_failed")?,
                );
                Some(serde_json::from_slice(&plaintext).map_err(|_| "action_failed")?)
            }
            None => None,
        };
        let updated = mutate(existing)?;
        let plaintext = Zeroizing::new(serde_json::to_vec(&updated).map_err(|_| "action_failed")?);
        let nonce = crate::crypto::random_bytes(12);
        let data =
            crate::crypto::encrypt_aes_gcm(key, &nonce, &plaintext).map_err(|_| "action_failed")?;
        vault
            .entries
            .insert(account.to_owned(), VaultEntry { nonce, data });
        check()?;
        Self::write_vault(path, &vault, guard).map_err(|_| "action_failed")?;
        Ok(updated)
    }

    /// Generation-checked vault write for callers that waited across an async
    /// step (such as mount teardown in 7AWzYH). Acquires the cross-process
    /// `VaultWriteGuard` first, then `VAULT_CACHE`, confirms the vault is still
    /// unlocked at `expected_generation` and matches the guarded path, and
    /// writes the entry atomically. Returns the previous plaintext value (if
    /// any) so callers can roll back on a secondary-file error.
    pub(crate) fn store_cached_for_generation(
        expected_generation: u64,
        account: &str,
        secret: &str,
    ) -> Result<Option<String>, String> {
        Self::reject_reserved_account(account).map_err(|e| e.to_string())?;
        let dir = {
            let cache = lock_vault_cache().map_err(|_| "Vault is locked".to_string())?;
            let (path, _) = cache
                .as_ref()
                .ok_or_else(|| "Vault is locked".to_string())?;
            Self::lock_dir(path)
                .map(Path::to_path_buf)
                .map_err(|e| e.to_string())?
        };
        let guard = VaultWriteGuard::acquire(&dir).map_err(|e| e.to_string())?;
        let cache = lock_vault_cache().map_err(|_| "Vault is locked".to_string())?;
        let (path, key) = cache
            .as_ref()
            .ok_or_else(|| "Vault is locked".to_string())?;
        if Self::cache_generation() != expected_generation || guard.covers(path).is_err() {
            return Err("Vault lock state changed; retry operation".to_string());
        }
        let mut vault = Self::read_vault(path).map_err(|e| e.to_string())?;
        Self::ensure_vault_opens_with(&vault, key).map_err(|e| e.to_string())?;
        let previous = match vault.entries.get(account) {
            Some(entry) => {
                let plaintext = Zeroizing::new(
                    crate::crypto::decrypt_aes_gcm(key, &entry.nonce, &entry.data)
                        .map_err(|e| e.to_string())?,
                );
                Some(String::from_utf8(plaintext.to_vec()).map_err(|e| e.to_string())?)
            }
            None => None,
        };
        let nonce = crate::crypto::random_bytes(12);
        let data = crate::crypto::encrypt_aes_gcm(key, &nonce, secret.as_bytes())
            .map_err(|e| e.to_string())?;
        vault
            .entries
            .insert(account.to_owned(), VaultEntry { nonce, data });
        Self::write_vault(path, &vault, &guard).map_err(|e| e.to_string())?;
        Ok(previous)
    }

    pub(crate) fn from_verified_key(vault_path: &Path, vault_key: &[u8; 32]) -> Self {
        Self {
            vault_path: vault_path.to_path_buf(),
            vault_key: *vault_key,
            vault_generation: None,
            origin_generation: None,
        }
    }

    /// Clear the vault cache (on lock)
    pub fn clear_cache() {
        if let Ok(mut cache) = lock_vault_cache() {
            if let Some((_, ref mut key)) = *cache {
                // GAP-E01: Zeroize vault key via Zeroize trait (constant-time)
                key.zeroize();
            }
            *cache = None;
            VAULT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        crate::ai_approval_window::refuse_all_waiting();
        crate::mcp_client_oauth::lifecycle::shared().invalidate_all();
        crate::mcp_client_install::invalidate_all();
    }

    // ---- Master Password Management ----

    /// Unlock vault with master password (master mode only), enforcing the
    /// vault's TOTP second factor when one is configured.
    ///
    /// This is the headless automation entry point (`mcp/mod.rs` via
    /// `AEROFTP_MASTER_PASSWORD`, CLI via `--master-password`). It completes
    /// W1.1: every unlock path routes through the same fail-closed TOTP gate. If
    /// the vault has a `totp_secret`, a valid `totp_code` (supplied by callers
    /// from `AEROFTP_TOTP_CODE`) is required before the key is cached; a missing
    /// or wrong code returns `TotpRequired` / `TotpInvalid` and never unlocks.
    /// The GUI uses `verify_master()` + `cache_vault()` for the interactive flow.
    pub fn unlock_with_master(
        password: &str,
        totp_code: Option<&str>,
    ) -> Result<(), CredentialError> {
        let key_file = VaultKeyFile::read()?;
        let passphrase = Zeroizing::new(key_file.decrypt_passphrase(password)?);
        let mut vault_key = Self::derive_vault_key(&passphrase);
        let vault_path = Self::vault_path()?;

        // W1.1 completion: enforce the vault's TOTP second factor on this
        // headless path too. When a `totp_secret` exists, a valid code (from
        // AEROFTP_TOTP_CODE, plumbed by the MCP/CLI callers) is required before
        // the key is cached. Fail closed: no code or a bad code never unlocks.
        if let Some(secret) = Self::totp_secret_with_key(&vault_path, &vault_key)?
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            let code = match totp_code.map(str::trim).filter(|c| !c.is_empty()) {
                Some(c) => c,
                None => {
                    vault_key.zeroize();
                    return Err(CredentialError::TotpRequired);
                }
            };
            let scoped_store = Self::from_verified_key(&vault_path, &vault_key);
            match crate::totp::verify_code_against_secret_with_store(&scoped_store, secret, code) {
                Ok(true) => {}
                _ => {
                    vault_key.zeroize();
                    return Err(CredentialError::TotpInvalid);
                }
            }
        }

        Self::open_and_cache(vault_path, vault_key)
    }

    /// A2-08: Verify master password and return vault key material WITHOUT caching.
    /// Used by unlock_credential_store to defer caching until after TOTP verification.
    pub fn verify_master(password: &str) -> Result<(PathBuf, [u8; 32]), CredentialError> {
        let key_file = VaultKeyFile::read()?;
        let passphrase = Zeroizing::new(key_file.decrypt_passphrase(password)?);
        let vault_key = Self::derive_vault_key(&passphrase);
        let vault_path = Self::vault_path()?;

        Self::verify_vault_key(&vault_path, &vault_key)?;

        Ok((vault_path, vault_key))
    }

    /// A2-08: Cache previously verified vault key material.
    /// Called after TOTP verification succeeds.
    pub(crate) fn cache_vault(vault_path: PathBuf, mut vault_key: [u8; 32]) {
        if let Ok(mut cache) = lock_vault_cache() {
            *cache = Some((vault_path, vault_key));
            VAULT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        vault_key.zeroize();
        info!("Credential vault opened and cached");
    }

    /// Read a vault secret with verified key material without opening the global cache.
    pub(crate) fn totp_secret_with_key(
        vault_path: &Path,
        vault_key: &[u8; 32],
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        Self::secret_with_key(vault_path, vault_key, "totp_secret")
    }

    /// Derive a domain-separated wrapping key for per-user partition metadata.
    ///
    /// This intentionally does not expose the raw vault key outside this
    /// module. The returned KEK is only valid for `user_partitions.db` row-key
    /// wrapping and is derived from the already-unlocked vault cache.
    pub(crate) fn derive_user_partition_wrapping_key(&self) -> [u8; 32] {
        use hkdf::Hkdf;
        use sha2::Sha256;

        let hk = Hkdf::<Sha256>::new(None, &self.vault_key);
        let mut out = [0u8; 32];
        hk.expand(b"aeroftp-user-partitions-v1", &mut out)
            .expect("HKDF expand");
        out
    }

    /// Enable master password: encrypt vault.key passphrase with user password
    pub fn enable_master_password(password: &str) -> Result<(), CredentialError> {
        Self::enable_master_password_in(
            &OsKeyring,
            keyring_account(),
            native_account_for_migration(),
            &config_dir()?,
            password,
        )
    }

    /// [`Self::enable_master_password`] for the config folder `dir`, against
    /// `slots`. The keyring read (which may wait for an unlock prompt and take
    /// the keyring claim lock), the vault check and Argon2 run before the vault
    /// lock; under the lock vault.key is read again, and if another process
    /// changed it meanwhile nothing is written.
    fn enable_master_password_in(
        slots: &dyn PassphraseSlots,
        default_account: &str,
        native_account: Option<&str>,
        dir: &Path,
        password: &str,
    ) -> Result<(), CredentialError> {
        if password.len() < 8 {
            return Err(CredentialError::PasswordTooShort);
        }

        let key_file = VaultKeyFile::read_in(dir)?;
        let passphrase = Zeroizing::new(match &key_file.mode {
            VaultKeyMode::LegacyAuto { passphrase } => *passphrase,
            VaultKeyMode::AutoKeyring { slot } => {
                load_passphrase_in(slots, slot, default_account, native_account)?
            }
            VaultKeyMode::Master { .. } => return Err(CredentialError::MasterAlreadySet),
        });
        // The keyring account may hold another vault's key (overwritten by an
        // earlier version). Encrypting that one under the master password, and
        // then removing it from the keyring, would lock both vaults.
        let vault_path = dir.join(VAULT_FILENAME);
        if vault_path.exists() {
            let mut vault_key = crate::crypto::derive_from_passphrase(&passphrase[..]);
            let verified = Self::verify_vault_key(&vault_path, &vault_key);
            vault_key.zeroize();
            verified.map_err(|e| match e {
                CredentialError::InvalidMasterPassword => CredentialError::Encryption(
                    "The key in the system keyring does not open this vault (it may be \
                     another vault's). Restore it from a keystore backup."
                        .to_string(),
                ),
                other => other,
            })?;
        }

        // Encrypt passphrase with Argon2id(password) + AES-GCM
        let salt = crate::crypto::random_bytes(32);
        let mut salt_arr = [0u8; 32];
        salt_arr.copy_from_slice(&salt);

        let key = Zeroizing::new(
            crate::crypto::derive_key_strong(password, &salt)
                .map_err(CredentialError::Encryption)?,
        );

        let nonce_bytes = crate::crypto::random_bytes(12);
        let mut nonce_arr = [0u8; 12];
        nonce_arr.copy_from_slice(&nonce_bytes);

        let encrypted_passphrase =
            crate::crypto::encrypt_aes_gcm(&key, &nonce_bytes, &passphrase[..])
                .map_err(CredentialError::Encryption)?;

        let new_key_file = VaultKeyFile {
            mode: VaultKeyMode::Master {
                salt: salt_arr,
                nonce: nonce_arr,
                encrypted_passphrase,
            },
        };
        // Held from the second read of vault.key to its write; dropped before
        // the keyring slot is released (lock order).
        let guard = VaultWriteGuard::acquire(dir)?;
        if VaultKeyFile::read_in(dir)?.to_bytes() != key_file.to_bytes() {
            return Err(CredentialError::Encryption(
                "vault.key changed while the master password was being enabled; try again"
                    .to_string(),
            ));
        }
        new_key_file.write(&guard)?;
        drop(guard);
        // Only an account this vault read its key from is cleared, and only while
        // it still holds that key. A LegacyAuto vault never had one: the default
        // account, if set, belongs to another vault.
        if let VaultKeyMode::AutoKeyring { slot } = &key_file.mode {
            release_slot_in(slots, slot.account_or(default_account), &passphrase);
        }

        info!("Master password enabled: vault.key encrypted");
        Ok(())
    }

    /// Disable master password: decrypt passphrase and store in cleartext
    pub fn disable_master_password(password: &str) -> Result<(), CredentialError> {
        Self::disable_master_password_in(&OsKeyring, keyring_account(), &config_dir()?, password)
    }

    /// [`Self::disable_master_password`] for the config folder `dir`, against `slots`.
    fn disable_master_password_in(
        slots: &dyn PassphraseSlots,
        default_account: &str,
        dir: &Path,
        password: &str,
    ) -> Result<(), CredentialError> {
        let key_file = VaultKeyFile::read_in(dir)?;
        let passphrase = Zeroizing::new(match &key_file.mode {
            VaultKeyMode::Master { .. } => key_file.decrypt_passphrase(password)?,
            VaultKeyMode::LegacyAuto { .. } | VaultKeyMode::AutoKeyring { .. } => {
                return Err(CredentialError::MasterNotSet)
            }
        });

        // Issue #333: do NOT fail closed when the keyring write fails. Enabling a
        // master password deletes the keyring slot, so disabling is a fresh write
        // back into it; on Windows (locked / portable Credential Manager) that
        // write can fail, and the old code returned early WITHOUT flipping
        // vault.key, leaving the user stuck in master mode with no way to remove
        // it. Land in an on-disk LegacyAuto key instead so removal always
        // completes (passphrase is file-permission protected: unix 0600 / Win ACL).
        // The default account is taken back only if it is still empty: another
        // vault may have claimed it while this one was in master mode.
        // The slot is claimed before the vault lock (lock order), so vault.key
        // is read again under the lock: if another process changed it
        // meanwhile, the claim is undone and nothing is written.
        let claimed = claim_slot_in(slots, default_account, &passphrase);
        // Undo the claim on every way out that leaves vault.key as it was. It
        // runs after the guard is dropped: the release takes the claim lock.
        let undo = |claimed: &Result<KeyringSlot, CredentialError>| {
            if let Ok(slot) = claimed {
                release_slot_in(slots, slot.account_or(default_account), &passphrase);
            }
        };
        let guard = match VaultWriteGuard::acquire(dir) {
            Ok(guard) => guard,
            Err(error) => {
                undo(&claimed);
                return Err(error);
            }
        };
        let unchanged = VaultKeyFile::read_in(dir).map(|now| now.to_bytes() == key_file.to_bytes());
        if !matches!(unchanged, Ok(true)) {
            drop(guard);
            undo(&claimed);
            return Err(unchanged.err().unwrap_or_else(|| {
                CredentialError::Encryption(
                    "vault.key changed while the master password was being disabled; try again"
                        .to_string(),
                )
            }));
        }
        let written = match &claimed {
            Ok(slot) => VaultKeyFile {
                mode: VaultKeyMode::AutoKeyring { slot: slot.clone() },
            }
            .write(&guard),
            Err(e) => {
                warn!(
                    "Master password disable: OS keyring unavailable ({e}); writing on-disk vault.key fallback"
                );
                VaultKeyFile {
                    mode: VaultKeyMode::LegacyAuto {
                        passphrase: *passphrase,
                    },
                }
                .write(&guard)
            }
        };
        drop(guard);
        if let Err(error) = written {
            undo(&claimed);
            return Err(error);
        }
        if claimed.is_ok() {
            info!("Master password disabled: vault key moved back to system keyring");
        } else {
            info!("Master password disabled: vault key written to on-disk fallback (no keyring)");
        }
        Ok(())
    }

    /// Change master password
    pub fn change_master_password(
        old_password: &str,
        new_password: &str,
    ) -> Result<(), CredentialError> {
        if new_password.len() < 8 {
            return Err(CredentialError::PasswordTooShort);
        }

        // The decryption (Argon2, or a keyring read that may take the keyring
        // claim lock) and the new Argon2 run before the vault lock; under it
        // vault.key is read again, and if it changed meanwhile nothing is written.
        let dir = config_dir()?;
        let key_file = VaultKeyFile::read_in(&dir)?;
        let passphrase = Zeroizing::new(key_file.decrypt_passphrase(old_password)?);

        // Re-encrypt with new password
        let salt = crate::crypto::random_bytes(32);
        let mut salt_arr = [0u8; 32];
        salt_arr.copy_from_slice(&salt);

        let key = Zeroizing::new(
            crate::crypto::derive_key_strong(new_password, &salt)
                .map_err(CredentialError::Encryption)?,
        );

        let nonce_bytes = crate::crypto::random_bytes(12);
        let mut nonce_arr = [0u8; 12];
        nonce_arr.copy_from_slice(&nonce_bytes);

        let encrypted_passphrase =
            crate::crypto::encrypt_aes_gcm(&key, &nonce_bytes, &passphrase[..])
                .map_err(CredentialError::Encryption)?;

        let new_key_file = VaultKeyFile {
            mode: VaultKeyMode::Master {
                salt: salt_arr,
                nonce: nonce_arr,
                encrypted_passphrase,
            },
        };
        let guard = VaultWriteGuard::acquire(&dir)?;
        if VaultKeyFile::read_in(&dir)?.to_bytes() != key_file.to_bytes() {
            return Err(CredentialError::Encryption(
                "vault.key changed while the master password was being changed; try again"
                    .to_string(),
            ));
        }
        new_key_file.write(&guard)?;

        info!("Master password changed");
        Ok(())
    }

    /// Lock: clear VAULT_CACHE
    pub fn lock() {
        Self::clear_cache();
        info!("Credential vault locked");
    }

    /// Check if vault.key is in master mode
    pub fn is_master_mode() -> bool {
        VaultKeyFile::is_master_mode()
    }

    /// Check if vault.key exists
    pub fn vault_exists() -> bool {
        VaultKeyFile::exists()
    }

    /// Read-only health probe of the credential vault, for `keystore status`.
    /// Never mutates state and never prompts. Reports the on-disk key mode and
    /// whether the vault can actually be opened with the available key material
    /// (i.e. whether the keyring entry still matches `vault.db`).
    pub fn health() -> VaultHealth {
        let vault_db_present = Self::vault_path().map(|p| p.exists()).unwrap_or(false);

        if !VaultKeyFile::exists() {
            return VaultHealth {
                mode: "absent".into(),
                vault_db_present,
                unlockable: false,
                needs_password: false,
                detail: "No vault.key: a fresh vault will be created on next start.".into(),
            };
        }

        match VaultKeyFile::read().map(|kf| kf.mode) {
            Ok(VaultKeyMode::AutoKeyring { slot }) => match Self::verify_auto_keyring() {
                Ok((_, mut key)) => {
                    key.zeroize();
                    VaultHealth {
                        mode: "auto-keyring".into(),
                        vault_db_present,
                        unlockable: true,
                        needs_password: false,
                        detail: format!(
                            "Keyring entry {KEYRING_SERVICE} / {} unlocks vault.db \
                             (zero-password mode is healthy).",
                            slot.account()
                        ),
                    }
                }
                Err(e) => VaultHealth {
                    mode: "auto-keyring".into(),
                    vault_db_present,
                    unlockable: false,
                    needs_password: false,
                    detail: format!(
                        "Keyring entry {KEYRING_SERVICE} / {} does NOT unlock vault.db ({e}). \
                         The keyring entry was lost or overwritten. Recover with: keystore \
                         repair --input <backup>.",
                        slot.account()
                    ),
                },
            },
            // Master mode is healthy but locked. A static probe cannot open it, so
            // rather than reporting it as broken (the old behaviour conflated
            // "needs password" with "unopenable"), consult AEROFTP_MASTER_PASSWORD
            // when present and actually verify it; otherwise flag needs_password.
            Ok(VaultKeyMode::Master { .. }) => match Self::master_password_from_env() {
                Some(pw) => match Self::verify_master(pw.as_str()) {
                    Ok((_, mut key)) => {
                        key.zeroize();
                        VaultHealth {
                            mode: "master".into(),
                            vault_db_present,
                            unlockable: true,
                            needs_password: false,
                            detail:
                                "Master-password mode: AEROFTP_MASTER_PASSWORD unlocks vault.db."
                                    .into(),
                        }
                    }
                    Err(_) => VaultHealth {
                        mode: "master".into(),
                        vault_db_present,
                        unlockable: false,
                        needs_password: true,
                        detail:
                            "Master-password mode: the supplied AEROFTP_MASTER_PASSWORD did NOT \
                                 unlock vault.db (wrong password)."
                                .into(),
                    },
                },
                None => VaultHealth {
                    mode: "master".into(),
                    vault_db_present,
                    unlockable: false,
                    needs_password: true,
                    detail:
                        "Master-password mode: healthy but locked. Provide --master-password / \
                             AEROFTP_MASTER_PASSWORD to unlock."
                            .into(),
                },
            },
            Ok(VaultKeyMode::LegacyAuto { .. }) => VaultHealth {
                mode: "legacy-auto".into(),
                vault_db_present,
                unlockable: true,
                needs_password: false,
                detail: "Legacy cleartext key: migrates to keyring on next start.".into(),
            },
            Err(e) => VaultHealth {
                mode: "unreadable".into(),
                vault_db_present,
                unlockable: false,
                needs_password: false,
                detail: format!("vault.key could not be read: {e}"),
            },
        }
    }

    /// Repair recovery: snapshot then remove `vault.db` + `vault.key` so the next
    /// `init()` recreates a fresh, internally-consistent vault (and, in
    /// zero-password mode, a fresh keyring entry). Used by `keystore repair` to
    /// recover a vault whose keyring entry was lost or overwritten: the
    /// intact-but-unopenable `vault.db` is preserved in the snapshot, and the
    /// caller restores the data from a `.aeroftp-keystore` backup after re-init.
    ///
    /// Returns the snapshot directory. Does NOT delete the keyring entry: the
    /// subsequent first-run init never overwrites an entry that holds a value
    /// (it may be another vault's), so a lost entry is recreated and an
    /// overwritten one is left alone while the fresh vault takes a named account.
    pub fn reset_with_snapshot(snapshot_label: &str) -> Result<PathBuf, CredentialError> {
        let dir = config_dir()?;
        let vault_db = dir.join(VAULT_FILENAME);
        let vault_key = VaultKeyFile::path()?;
        let snapshot_dir = dir.join(format!("repair-snapshot-{snapshot_label}"));
        std::fs::create_dir_all(&snapshot_dir)?;
        // Snapshot and removal of both files are one step for other processes;
        // the guard is dropped before clear_cache (lock order).
        let guard = VaultWriteGuard::acquire(&dir)?;
        if vault_db.exists() {
            std::fs::copy(&vault_db, snapshot_dir.join(VAULT_FILENAME))?;
        }
        if vault_key.exists() {
            std::fs::copy(&vault_key, snapshot_dir.join(VAULTKEY_FILENAME))?;
        }
        // Remove the live files so init() performs a fresh first-run.
        if vault_db.exists() {
            std::fs::remove_file(&vault_db)?;
        }
        if vault_key.exists() {
            std::fs::remove_file(&vault_key)?;
        }
        drop(guard);
        Self::clear_cache();
        Ok(snapshot_dir)
    }

    // ---- CRUD Operations ----

    // A2-07: Reserved account names that must not be accessed by external callers.
    const RESERVED_KEYS: &[&str] = &[
        "totp_secret",
        "master_password_hash",
        "vault_key",
        "totp_rate_limit",
    ];
    const RESERVED_PREFIX: &str = "__sys_";

    fn is_reserved_account(account: &str) -> bool {
        Self::RESERVED_KEYS.contains(&account) || account.starts_with(Self::RESERVED_PREFIX)
    }

    fn reject_reserved_account(account: &str) -> Result<(), CredentialError> {
        if Self::is_reserved_account(account) {
            return Err(CredentialError::Encryption(
                "Reserved account name".to_string(),
            ));
        }
        Ok(())
    }

    /// Store a credential
    pub fn store(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
        Self::reject_reserved_account(account)?;
        self.store_entry(account, secret)
    }

    /// Replace exactly the credential observed before a remote refresh. Read,
    /// comparison and write share the cross-process vault lock, so a fresh login
    /// cannot be overwritten by a refresh that started with an older token.
    pub(crate) fn replace_secret_if_unchanged(
        &self,
        account: &str,
        expected: &str,
        replacement: &str,
    ) -> Result<bool, CredentialError> {
        Self::reject_reserved_account(account)?;
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        let Some(entry) = vault.entries.get(account) else {
            return Ok(false);
        };
        let plaintext = Zeroizing::new(
            crate::crypto::decrypt_aes_gcm(&self.vault_key, &entry.nonce, &entry.data)
                .map_err(CredentialError::Encryption)?,
        );
        use subtle::ConstantTimeEq;
        if !bool::from(plaintext.as_slice().ct_eq(expected.as_bytes())) {
            return Ok(false);
        }
        let nonce = crate::crypto::random_bytes(12);
        let data = crate::crypto::encrypt_aes_gcm(&self.vault_key, &nonce, replacement.as_bytes())
            .map_err(CredentialError::Encryption)?;
        vault
            .entries
            .insert(account.to_owned(), VaultEntry { nonce, data });
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        Ok(true)
    }

    /// Stores `secret` under `account` and returns the value it replaced
    /// (`None`: there was none), read and written under one cross-process
    /// vault lock, so the value returned is the one this write replaced and
    /// never one read before another writer stored its own. A previous value
    /// that cannot be decrypted refuses the write.
    pub(crate) fn store_returning_previous(
        &self,
        account: &str,
        secret: &str,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        Self::reject_reserved_account(account)?;
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        let previous = match vault.entries.get(account) {
            Some(entry) => {
                let plaintext = Zeroizing::new(
                    crate::crypto::decrypt_aes_gcm(&self.vault_key, &entry.nonce, &entry.data)
                        .map_err(CredentialError::Encryption)?,
                );
                let previous = std::str::from_utf8(&plaintext)
                    .map_err(|e| CredentialError::Encryption(e.to_string()))?;
                Some(Zeroizing::new(previous.to_owned()))
            }
            None => None,
        };
        let nonce = crate::crypto::random_bytes(12);
        let data = crate::crypto::encrypt_aes_gcm(&self.vault_key, &nonce, secret.as_bytes())
            .map_err(CredentialError::Encryption)?;
        vault
            .entries
            .insert(account.to_owned(), VaultEntry { nonce, data });
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        info!("Credential stored: {}", account);
        Ok(previous)
    }

    /// Deletes `account` only while it still holds `expected`, so a write
    /// being undone never removes a value another writer stored since.
    /// Whether it was deleted.
    pub(crate) fn delete_secret_if_unchanged(
        &self,
        account: &str,
        expected: &str,
    ) -> Result<bool, CredentialError> {
        Self::reject_reserved_account(account)?;
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        let Some(entry) = vault.entries.get(account) else {
            return Ok(false);
        };
        let plaintext = Zeroizing::new(
            crate::crypto::decrypt_aes_gcm(&self.vault_key, &entry.nonce, &entry.data)
                .map_err(CredentialError::Encryption)?,
        );
        use subtle::ConstantTimeEq;
        if !bool::from(plaintext.as_slice().ct_eq(expected.as_bytes())) {
            return Ok(false);
        }
        vault.entries.remove(account);
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        Ok(true)
    }

    /// Put `value` under `account` (`None`: remove it) only while it holds
    /// `expected` (`None`: absent), under the cross-process vault lock, so a
    /// write being undone never replaces a value another writer stored since.
    /// Whether it was written.
    pub(crate) fn swap_secret_if(
        &self,
        account: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> Result<bool, CredentialError> {
        match (expected, value) {
            (Some(expected), Some(value)) => {
                self.replace_secret_if_unchanged(account, expected, value)
            }
            (Some(expected), None) => self.delete_secret_if_unchanged(account, expected),
            (None, Some(value)) => self.store_secret_if_absent(account, value),
            (None, None) => match self.get(account) {
                Ok(_) => Ok(false),
                Err(CredentialError::NotFound(_)) => Ok(true),
                Err(e) => Err(e),
            },
        }
    }

    /// Legacy migration never replaces an authorization created in the meantime.
    pub(crate) fn store_secret_if_absent(
        &self,
        account: &str,
        secret: &str,
    ) -> Result<bool, CredentialError> {
        Self::reject_reserved_account(account)?;
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        if vault.entries.contains_key(account) {
            return Ok(false);
        }
        let nonce = crate::crypto::random_bytes(12);
        let data = crate::crypto::encrypt_aes_gcm(&self.vault_key, &nonce, secret.as_bytes())
            .map_err(CredentialError::Encryption)?;
        vault
            .entries
            .insert(account.to_owned(), VaultEntry { nonce, data });
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        Ok(true)
    }

    /// Rebind the observed legacy entry and remove that same entry atomically.
    /// Both a newer source and an occupied destination win over migration.
    pub(crate) fn move_secret_if_unchanged(
        &self,
        source: &str,
        destination: &str,
        expected: &str,
    ) -> Result<bool, CredentialError> {
        Self::reject_reserved_account(source)?;
        Self::reject_reserved_account(destination)?;
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        if vault.entries.contains_key(destination) {
            return Ok(false);
        }
        let Some(entry) = vault.entries.get(source) else {
            return Ok(false);
        };
        let plaintext = Zeroizing::new(
            crate::crypto::decrypt_aes_gcm(&self.vault_key, &entry.nonce, &entry.data)
                .map_err(CredentialError::Encryption)?,
        );
        use subtle::ConstantTimeEq;
        if !bool::from(plaintext.as_slice().ct_eq(expected.as_bytes())) {
            return Ok(false);
        }
        let entry = vault
            .entries
            .remove(source)
            .expect("entry inspected under write lock");
        vault.entries.insert(destination.to_owned(), entry);
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        Ok(true)
    }

    /// A2-05: Internal store that bypasses reserved key check.
    /// Used by totp_enable to atomically store the TOTP secret.
    pub(crate) fn store_internal(
        &self,
        account: &str,
        secret: &str,
    ) -> Result<(), CredentialError> {
        self.store_entry(account, secret)
    }

    /// Apply several entry updates in ONE vault write: each `Some` stores the
    /// plaintext, each `None` removes the key. Read, change and write share
    /// the cross-process vault lock, so an interrupted update can never
    /// publish one key without the others.
    pub(crate) fn store_entries(
        &self,
        updates: &[(&str, Option<&str>)],
    ) -> Result<(), CredentialError> {
        for (account, _) in updates {
            Self::reject_reserved_account(account)?;
            #[cfg(test)]
            if store_fails_for(account) {
                return Err(CredentialError::Io(std::io::Error::other(
                    "store refused (test)",
                )));
            }
        }
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        for (account, secret) in updates {
            match secret {
                Some(secret) => {
                    let nonce = crate::crypto::random_bytes(12);
                    let data =
                        crate::crypto::encrypt_aes_gcm(&self.vault_key, &nonce, secret.as_bytes())
                            .map_err(CredentialError::Encryption)?;
                    vault
                        .entries
                        .insert((*account).to_string(), VaultEntry { nonce, data });
                }
                None => {
                    vault.entries.remove(*account);
                }
            }
        }
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        Ok(())
    }

    /// Shared store implementation
    fn store_entry(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
        #[cfg(test)]
        if store_fails_for(account) {
            return Err(CredentialError::Io(std::io::Error::other(
                "store refused (test)",
            )));
        }
        // Read under the lock, so a write of another process is never lost.
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        // A store `reopen`ed for a deferred write is bound to the vault
        // generation it captured: VAULT_CACHE is the innermost lock and is
        // held from the check through the write, so a lock or a reopen of
        // the vault cannot move the generation mid-commit and the stale key
        // never writes (review on #1712).
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        let nonce = crate::crypto::random_bytes(12);
        let data = crate::crypto::encrypt_aes_gcm(&self.vault_key, &nonce, secret.as_bytes())
            .map_err(CredentialError::Encryption)?;
        vault
            .entries
            .insert(account.to_string(), VaultEntry { nonce, data });
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        info!("Credential stored: {}", account);
        Ok(())
    }

    /// Retrieve a credential
    pub fn get_secret(&self, account: &str) -> Result<Zeroizing<String>, CredentialError> {
        Self::reject_reserved_account(account)?;
        Self::secret_with_key(&self.vault_path, &self.vault_key, account)?
            .ok_or_else(|| CredentialError::NotFound(account.to_string()))
    }

    pub fn get(&self, account: &str) -> Result<String, CredentialError> {
        self.get_secret(account).map(|secret| secret.to_string())
    }

    pub(crate) fn get_internal_secret(
        &self,
        account: &str,
    ) -> Result<Zeroizing<String>, CredentialError> {
        Self::secret_with_key(&self.vault_path, &self.vault_key, account)?
            .ok_or_else(|| CredentialError::NotFound(account.to_string()))
    }

    pub(crate) fn get_internal(&self, account: &str) -> Result<String, CredentialError> {
        self.get_internal_secret(account)
            .map(|secret| secret.to_string())
    }

    fn secret_with_key(
        vault_path: &Path,
        vault_key: &[u8; 32],
        account: &str,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        let vault = Self::read_vault(vault_path)?;
        let entry = vault.entries.get(account);
        let Some(entry) = entry else {
            return Ok(None);
        };
        let plaintext = crate::crypto::decrypt_aes_gcm(vault_key, &entry.nonce, &entry.data)
            .map_err(CredentialError::Encryption)?;
        let secret =
            String::from_utf8(plaintext).map_err(|e| CredentialError::Encryption(e.to_string()))?;
        Ok(Some(Zeroizing::new(secret)))
    }

    /// Delete a credential
    pub fn delete(&self, account: &str) -> Result<(), CredentialError> {
        Self::reject_reserved_account(account)?;
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path)?)?;
        let _cache = self.authorized_cache()?;
        let mut vault = Self::read_vault(&self.vault_path)?;
        Self::ensure_vault_opens_with(&vault, &self.vault_key)?;
        // Deleting a name with nothing stored under it succeeds as before, but
        // leaves the vault file alone and claims no deletion: the GUI consumes
        // the legacy `config_server_groups`/`config_favorite_servers` blobs on
        // every start, which rewrote the vault and logged four deletions.
        if vault.entries.remove(account).is_none() {
            tracing::debug!("Credential delete: nothing stored under {}", account);
            return Ok(());
        }
        Self::write_vault(&self.vault_path, &vault, &guard)?;
        info!("Credential deleted: {}", account);
        Ok(())
    }

    /// Flip one ciphertext byte of `account`'s entry, so reading it fails
    /// with an `Encryption` error while every other entry still reads.
    #[cfg(test)]
    pub(crate) fn corrupt_entry_for_test(&self, account: &str) {
        let guard = VaultWriteGuard::acquire(Self::lock_dir(&self.vault_path).unwrap()).unwrap();
        let mut vault = Self::read_vault(&self.vault_path).unwrap();
        vault
            .entries
            .get_mut(account)
            .expect("entry to corrupt")
            .data[0] ^= 0xff;
        Self::write_vault(&self.vault_path, &vault, &guard).unwrap();
    }

    /// List all stored account names
    pub fn list_accounts(&self) -> Result<Vec<String>, CredentialError> {
        let vault = Self::read_vault(&self.vault_path)?;
        Ok(vault.entries.keys().cloned().collect())
    }

    // ---- Internal Helpers ----

    fn vault_path() -> Result<PathBuf, CredentialError> {
        let dir = config_dir()?;
        Ok(dir.join(VAULT_FILENAME))
    }

    fn read_vault(path: &Path) -> Result<VaultFile, CredentialError> {
        // KEYSTORE-04: cap the on-disk size before the unbounded serde_json
        // parse. A legitimate vault is a few KiB even with hundreds of
        // entries; this guards against a corrupted or hostile file forcing an
        // arbitrarily large allocation during deserialization. 64 MiB is far
        // above any real vault yet bounds the worst case.
        const MAX_VAULT_BYTES: u64 = 64 * 1024 * 1024;
        let len = with_acl_repair(path, || std::fs::metadata(path).map(|m| m.len()))?;
        if len > MAX_VAULT_BYTES {
            return Err(CredentialError::Serialization(format!(
                "vault file too large: {} bytes (max {} bytes)",
                len, MAX_VAULT_BYTES
            )));
        }
        let data = with_acl_repair(path, || std::fs::read(path))?;
        // The kind and position only: serde's own text quotes the offending
        // value, which must not reach an error string.
        serde_json::from_slice(&data)
            .map_err(|e| CredentialError::Serialization(crate::util::describe_json_error(&e)))
    }

    fn write_vault(
        path: &Path,
        vault: &VaultFile,
        guard: &VaultWriteGuard,
    ) -> Result<(), CredentialError> {
        let data = serde_json::to_vec_pretty(vault)
            .map_err(|e| CredentialError::Serialization(e.to_string()))?;
        // A2-01: Atomic write via temp+rename to prevent corruption on crash
        write_atomically(path, &data, guard)
    }
}

// ============ Shared Helpers ============

// fsync_file_and_parent removed: fsync logic is now inline in write_vault/VaultKeyFile::write
// with platform-specific handling (Windows can't open directories as files)

/// Run a read against a vault file, repairing a locked-out Windows ACL once
/// before giving up.
///
/// Earlier releases hardened `vault.key` / `vault.db` by shelling out to
/// `icacls <path> /inheritance:r /grant:r %USERNAME%:F`. On a domain-joined
/// machine the unqualified `%USERNAME%` can resolve to a local account with
/// the same name, so inheritance was stripped and the grant landed on a
/// different SID: the interactive user was left owning a file they could not
/// read, write or delete. Rebooting does not help — it is an ACL, not a lock.
///
/// The owner keeps `WRITE_DAC` implicitly even when the DACL grants nothing,
/// so we can restore inheritance from inside the app and carry on instead of
/// stranding the user's credentials behind a `takeown`. On non-Windows the
/// repair is a no-op and the original error is returned unchanged.
fn with_acl_repair<T>(
    path: &Path,
    op: impl Fn() -> std::io::Result<T>,
) -> Result<T, CredentialError> {
    let err = match op() {
        Ok(value) => return Ok(value),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => e,
        Err(e) => return Err(CredentialError::Io(e)),
    };
    match crate::windows_acl::repair_access_if_locked(path) {
        Ok(true) => {
            warn!(
                "Restored inherited permissions on {} (locked out by an earlier vault hardening)",
                path.display()
            );
            op().map_err(CredentialError::Io)
        }
        Ok(false) => Err(CredentialError::Io(err)),
        Err(repair_err) => {
            warn!(
                "Could not repair permissions on {}: {repair_err}",
                path.display()
            );
            Err(CredentialError::Io(err))
        }
    }
}

/// Get aeroftp config directory, creating it with secure permissions if needed.
///
/// Resolution order:
///   1. Portable mode: `<exe-dir>/data/aeroftp` in release, or
///      `<exe-dir>/data/aeroftp-dev` in debug. This keeps the vault, master
///      passphrase reference, and per-app secrets self-contained inside the
///      portable folder.
///   2. Standard release install: the historical `aeroftp` config leaf — the
///      historical location, preserved for backwards compatibility.
///   3. Standard debug build: `dirs::config_dir().join("aeroftp-dev")`, so
///      local development never touches an installed release vault.
fn config_dir() -> Result<PathBuf, CredentialError> {
    let dir = crate::portable::credential_store_dir().ok_or_else(|| {
        CredentialError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No config directory",
        ))
    })?;
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
        ensure_secure_permissions(&dir)?;
    }
    Ok(dir)
}

/// Ensure secure file/directory permissions (0o600 files, 0o700 dirs on Unix; ACL on Windows)
pub(crate) fn ensure_secure_permissions(path: &Path) -> Result<(), CredentialError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if path.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(windows)]
    {
        crate::windows_acl::restrict_to_owner(path);
    }
    Ok(())
}

/// Ensure the entire aeroftp config directory has secure permissions
pub(crate) fn harden_config_directory() -> Result<(), CredentialError> {
    let dir = config_dir()?;
    if dir.exists() {
        ensure_secure_permissions(&dir)?;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                ensure_secure_permissions(&path)?;
                if path.is_dir() {
                    if let Ok(sub_entries) = std::fs::read_dir(&path) {
                        for sub_entry in sub_entries.flatten() {
                            ensure_secure_permissions(&sub_entry.path())?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Securely delete a file (overwrite in-place with zeros then random, then remove)
/// Uses OpenOptions without truncate to preserve original file size on disk.
/// Chunked writes (1 MiB) prevent OOM on large files.
pub fn secure_delete(path: &Path) -> Result<(), CredentialError> {
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    if path.exists() {
        let size = std::fs::metadata(path)?.len() as usize;
        if size > 0 {
            const CHUNK: usize = 1024 * 1024; // 1 MiB
            let zeros = vec![0u8; CHUNK.min(size)];

            // Pass 1: overwrite in-place with zeros (no truncate)
            {
                let mut f = OpenOptions::new().write(true).open(path)?;
                f.seek(SeekFrom::Start(0))?;
                let mut remaining = size;
                while remaining > 0 {
                    let n = remaining.min(CHUNK);
                    f.write_all(&zeros[..n])?;
                    remaining -= n;
                }
                f.sync_all()?;
            }

            // Pass 2: overwrite in-place with random data
            {
                let mut f = OpenOptions::new().write(true).open(path)?;
                f.seek(SeekFrom::Start(0))?;
                let mut remaining = size;
                while remaining > 0 {
                    let n = remaining.min(CHUNK);
                    let random = crate::crypto::random_bytes(n);
                    f.write_all(&random)?;
                    remaining -= n;
                }
                f.sync_all()?;
            }
        }
        std::fs::remove_file(path)?;
        info!("Securely deleted: {:?}", path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{keyring_account_for, CredentialStore};
    #[test]
    fn legacy_migration_preserves_concurrent_authorization_at_either_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-vault.json");
        CredentialStore::write_test_vault(&path, &[24; 32]);
        let store = CredentialStore::from_verified_key(&path, &[24; 32]);
        store.store("legacy", "A").unwrap();
        store.store("profile", "B").unwrap();
        assert!(!store
            .move_secret_if_unchanged("legacy", "profile", "A")
            .unwrap());
        assert_eq!(store.get("profile").unwrap(), "B");
        assert_eq!(store.get("legacy").unwrap(), "A");
        store.delete("profile").unwrap();
        store.store("legacy", "new-source").unwrap();
        assert!(!store
            .move_secret_if_unchanged("legacy", "profile", "A")
            .unwrap());
        assert_eq!(store.get("legacy").unwrap(), "new-source");
        assert!(store
            .move_secret_if_unchanged("legacy", "profile", "new-source")
            .unwrap());
        assert!(store.get("legacy").is_err());
        assert_eq!(store.get("profile").unwrap(), "new-source");
        assert!(!store
            .store_secret_if_absent("profile", "stale-plaintext")
            .unwrap());
        assert_eq!(store.get("profile").unwrap(), "new-source");
    }

    #[test]
    fn conditional_secret_refresh_never_overwrites_a_new_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-vault.json");
        CredentialStore::write_test_vault(&path, &[24; 32]);
        let store = CredentialStore::from_verified_key(&path, &[24; 32]);
        store.store("oauth_fixture", "login-A").unwrap();
        store.store("oauth_fixture", "login-B").unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(!store
            .replace_secret_if_unchanged("oauth_fixture", "login-A", "refresh-A")
            .unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(store.get("oauth_fixture").unwrap(), "login-B");
        assert!(store
            .replace_secret_if_unchanged("oauth_fixture", "login-B", "refresh-B")
            .unwrap());
        assert_eq!(store.get("oauth_fixture").unwrap(), "refresh-B");
        store.delete("oauth_fixture").unwrap();
        assert!(!store
            .replace_secret_if_unchanged("oauth_fixture", "refresh-B", "resurrected")
            .unwrap());
        assert!(store
            .replace_secret_if_unchanged("__sys_forbidden", "a", "b")
            .is_err());
    }

    #[test]
    fn conditional_secret_refresh_serializes_competing_process_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-vault.json");
        CredentialStore::write_test_vault(&path, &[24; 32]);
        CredentialStore::from_verified_key(&path, &[24; 32])
            .store("oauth_fixture", "initial")
            .unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|index| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let store = CredentialStore::from_verified_key(&path, &[24; 32]);
                    barrier.wait();
                    store
                        .replace_secret_if_unchanged(
                            "oauth_fixture",
                            "initial",
                            &format!("winner-{index}"),
                        )
                        .unwrap()
                })
            })
            .collect();
        assert_eq!(
            workers
                .into_iter()
                .map(|w| usize::from(w.join().unwrap()))
                .sum::<usize>(),
            1
        );
    }

    #[test]
    fn deleting_an_absent_credential_succeeds_and_leaves_the_vault_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-vault.json");
        CredentialStore::write_test_vault(&path, &[24; 32]);
        let store = CredentialStore::from_verified_key(&path, &[24; 32]);
        store
            .store("kept_fixture", "ARTIFICIAL-TEST-VALUE")
            .unwrap();
        // Trailing blank lines parse fine but any rewrite drops them, so they
        // show whether the file was written again.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"\n\n");
        std::fs::write(&path, &bytes).unwrap();

        assert!(store.delete("absent_fixture").is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        assert!(store.delete("kept_fixture").is_ok());
        assert_ne!(std::fs::read(&path).unwrap(), bytes);
        assert!(store.get("kept_fixture").is_err());
    }

    #[test]
    fn gui_config_transaction_preserves_concurrent_deltas_and_saved_secret() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-vault.json");
        CredentialStore::write_test_vault(&path, &[24; 32]);
        let store = CredentialStore::from_verified_key(&path, &[24; 32]);
        store
            .store("ai_apikey_fixture", "ARTIFICIAL-TEST-KEY")
            .unwrap();
        store
            .store("config_app_settings", "{\"confirmBeforeDelete\":true}")
            .unwrap();
        std::thread::scope(|scope| {
            for (key, value) in [("fontSize", json!(16)), ("dateFormat", json!("iso"))] {
                let path = &path;
                scope.spawn(move || {
                    CredentialStore::update_gui_config_with_key(
                        path,
                        &[24; 32],
                        "config_app_settings",
                        || Ok(()),
                        |existing| {
                            let mut value_map = existing.unwrap();
                            value_map[key] = value;
                            Ok(value_map)
                        },
                    )
                    .unwrap();
                });
            }
        });
        let stored: serde_json::Value =
            serde_json::from_str(&store.get("config_app_settings").unwrap()).unwrap();
        assert_eq!(
            stored,
            json!({"confirmBeforeDelete":true,"fontSize":16,"dateFormat":"iso"})
        );
        assert_eq!(
            store.get("ai_apikey_fixture").unwrap(),
            "ARTIFICIAL-TEST-KEY"
        );
        let before = std::fs::read(&path).unwrap();
        let calls = std::cell::Cell::new(0);
        assert!(CredentialStore::update_gui_config_with_key(
            &path,
            &[24; 32],
            "config_app_settings",
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    Err("gui_timeout".into())
                } else {
                    Ok(())
                }
            },
            |_| Ok(json!({"fontSize":18}))
        )
        .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(CredentialStore::update_gui_config(
            0,
            "ai_apikey_fixture",
            || Ok(()),
            |_| Ok(json!({}))
        )
        .is_err());
    }

    #[test]
    fn reserved_account_guard_covers_system_keys_and_prefix() {
        for account in [
            "totp_secret",
            "master_password_hash",
            "vault_key",
            "totp_rate_limit",
            "__sys_anything",
        ] {
            assert!(CredentialStore::is_reserved_account(account));
            assert!(CredentialStore::reject_reserved_account(account).is_err());
        }

        assert!(!CredentialStore::is_reserved_account("server_profile_123"));
        assert!(CredentialStore::reject_reserved_account("server_profile_123").is_ok());
    }

    #[test]
    fn keyring_account_splits_scope_and_debug_slots() {
        use super::KeyringScope::*;
        assert_eq!(keyring_account_for(Native, false), "vault-passphrase");
        assert_eq!(keyring_account_for(Native, true), "vault-passphrase-dev");
        assert_eq!(
            keyring_account_for(Portable, false),
            "vault-passphrase-portable"
        );
        assert_eq!(
            keyring_account_for(Portable, true),
            "vault-passphrase-portable-dev"
        );
    }

    /// The core data-safety guarantee: an install with its own config directory
    /// (Flatpak, Snap, portable) must resolve to a DIFFERENT keyring slot than a
    /// native install, so a fresh vault in one can never overwrite the other's
    /// auto-generated passphrase in the shared OS keyring. Every slot must be
    /// unique.
    #[test]
    fn every_scope_has_a_distinct_keyring_slot() {
        use super::KeyringScope::*;
        let mut slots = std::collections::HashSet::new();
        for scope in [Native, Portable, Flatpak, Snap] {
            for debug in [false, true] {
                let slot = keyring_account_for(scope, debug);
                assert!(
                    slots.insert(slot),
                    "duplicate keyring slot {slot:?} for {scope:?} debug={debug}"
                );
            }
        }
        // The native release slot name is frozen: changing it would orphan every
        // existing native vault. Guard it explicitly.
        assert_eq!(keyring_account_for(Native, false), "vault-passphrase");
        assert_eq!(
            keyring_account_for(Flatpak, false),
            "vault-passphrase-flatpak"
        );
        assert_eq!(keyring_account_for(Snap, false), "vault-passphrase-snap");
    }

    mod keyring_slots {
        use super::super::{
            acquire_claim_lock, claim_lock_dir, claim_slot_in, load_passphrase_in, release_slot_in,
            ClaimLock, CredentialError, HeldLock, KeyringSlot, PassphraseSlots, SlotContent,
            VaultKeyFile, VaultKeyMode, BASE64, PASSPHRASE_LEN,
        };
        use base64::Engine as _;
        use std::cell::{Cell, RefCell};
        use std::collections::{HashMap, HashSet};
        use std::path::PathBuf;
        use std::rc::Rc;
        use std::sync::{Arc, Barrier, Mutex};
        use std::time::Duration;
        use zeroize::Zeroizing;

        const DEFAULT: &str = "vault-passphrase-dev";

        /// An in-memory keyring with the failure modes the slot rules care about.
        /// It checks that every write and every delete happens under the lock.
        #[derive(Default)]
        struct MemSlots {
            entries: RefCell<HashMap<String, String>>,
            unreadable: HashSet<String>,
            drop_writes: bool,
            lock_fails: bool,
            held: Rc<Cell<bool>>,
            writes: Cell<usize>,
        }

        struct Held(Rc<Cell<bool>>);

        impl Drop for Held {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }

        impl MemSlots {
            fn with(entries: &[(&str, &str)]) -> Self {
                let slots = Self::default();
                for (account, value) in entries {
                    slots
                        .entries
                        .borrow_mut()
                        .insert(account.to_string(), value.to_string());
                }
                slots
            }
            fn get(&self, account: &str) -> Option<String> {
                self.entries.borrow().get(account).cloned()
            }
        }

        impl PassphraseSlots for MemSlots {
            fn read(&self, account: &str) -> SlotContent {
                if self.unreadable.contains(account) {
                    return SlotContent::Unreadable("locked".into());
                }
                match self.entries.borrow().get(account) {
                    Some(value) => SlotContent::Holds(Zeroizing::new(value.clone())),
                    None => SlotContent::Empty,
                }
            }
            fn write(&self, account: &str, encoded: &str) -> Result<(), String> {
                assert!(self.held.get(), "write of {account} outside the lock");
                self.writes.set(self.writes.get() + 1);
                if !self.drop_writes {
                    self.entries
                        .borrow_mut()
                        .insert(account.to_string(), encoded.to_string());
                }
                Ok(())
            }
            fn delete(&self, account: &str) {
                assert!(
                    self.held.get() || self.lock_fails,
                    "delete of {account} outside the lock"
                );
                self.entries.borrow_mut().remove(account);
            }
            fn lock(&self) -> Result<ClaimLock, String> {
                // A second lock in the same process would wait on the first.
                assert!(!self.held.get(), "the keyring lock is not re-entrant");
                if self.lock_fails {
                    return Err("held elsewhere".into());
                }
                self.held.set(true);
                Ok(ClaimLock {
                    _guard: Box::new(Held(self.held.clone())),
                })
            }
        }

        /// One process's view of a keyring shared with others: reads are slower
        /// than the lock's retry interval, so two claims overlap unless the lock
        /// is held from the first read to the read-back.
        struct SharedSlots {
            entries: Arc<Mutex<HashMap<String, String>>>,
            lock_path: PathBuf,
        }

        impl PassphraseSlots for SharedSlots {
            fn read(&self, account: &str) -> SlotContent {
                let value = self.entries.lock().unwrap().get(account).cloned();
                std::thread::sleep(Duration::from_millis(150));
                match value {
                    Some(value) => SlotContent::Holds(Zeroizing::new(value)),
                    None => SlotContent::Empty,
                }
            }
            fn write(&self, account: &str, encoded: &str) -> Result<(), String> {
                self.entries
                    .lock()
                    .unwrap()
                    .insert(account.to_string(), encoded.to_string());
                Ok(())
            }
            fn delete(&self, account: &str) {
                self.entries.lock().unwrap().remove(account);
            }
            fn lock(&self) -> Result<ClaimLock, String> {
                acquire_claim_lock(&self.lock_path, Duration::from_secs(10))
            }
        }

        fn key(byte: u8) -> [u8; PASSPHRASE_LEN] {
            [byte; PASSPHRASE_LEN]
        }

        fn enc(byte: u8) -> String {
            BASE64.encode(key(byte))
        }

        fn auto_keyring_bytes(slot: KeyringSlot) -> Vec<u8> {
            VaultKeyFile {
                mode: VaultKeyMode::AutoKeyring { slot },
            }
            .to_bytes()
        }

        fn parse_slot(data: &[u8]) -> Result<KeyringSlot, CredentialError> {
            match VaultKeyFile::from_bytes(data)?.mode {
                VaultKeyMode::AutoKeyring { slot } => Ok(slot),
                _ => panic!("not an AutoKeyring record"),
            }
        }

        #[test]
        fn a_fresh_vault_never_overwrites_an_occupied_default_account() {
            let slots = MemSlots::with(&[(DEFAULT, &enc(0xA1))]);

            let slot = claim_slot_in(&slots, DEFAULT, &key(0xB2)).unwrap();

            assert_eq!(slots.get(DEFAULT), Some(enc(0xA1)), "the other vault's key");
            let KeyringSlot::Named(account) = slot else {
                panic!("expected a named account");
            };
            assert!(account.starts_with("vault-passphrase-dev-"), "{account}");
            assert_eq!(slots.get(&account), Some(enc(0xB2)));
            assert_eq!(
                parse_slot(&auto_keyring_bytes(KeyringSlot::Named(account.clone()))).unwrap(),
                KeyringSlot::Named(account)
            );
        }

        #[test]
        fn an_empty_default_account_is_taken_and_written_as_the_original_record() {
            let slots = MemSlots::default();

            let slot = claim_slot_in(&slots, DEFAULT, &key(0xB2)).unwrap();

            assert_eq!(slot, KeyringSlot::Default);
            assert_eq!(slots.get(DEFAULT), Some(enc(0xB2)));
            // Byte for byte what every earlier version writes and reads.
            assert_eq!(
                auto_keyring_bytes(slot),
                b"AEROVKEY\x02\x02\x00\x00".to_vec()
            );
        }

        #[test]
        fn a_default_account_holding_this_same_key_is_not_shared() {
            let slots = MemSlots::with(&[(DEFAULT, &enc(0xB2))]);

            let slot = claim_slot_in(&slots, DEFAULT, &key(0xB2)).unwrap();

            // Two vault.key files naming one account: either one's release would
            // clear the other's key.
            let KeyringSlot::Named(account) = slot else {
                panic!("an occupied account must not be adopted");
            };
            assert_eq!(slots.get(&account), Some(enc(0xB2)));
            assert_eq!(slots.get(DEFAULT), Some(enc(0xB2)), "left as it was");
        }

        #[test]
        fn an_unreadable_default_account_is_treated_as_taken() {
            let mut slots = MemSlots::default();
            slots.unreadable.insert(DEFAULT.to_string());

            let slot = claim_slot_in(&slots, DEFAULT, &key(0xB2)).unwrap();

            assert!(matches!(slot, KeyringSlot::Named(_)));
            assert_eq!(slots.get(DEFAULT), None, "never written");
        }

        #[test]
        fn a_keyring_write_that_does_not_read_back_is_an_error() {
            let slots = MemSlots {
                drop_writes: true,
                ..Default::default()
            };

            // The caller falls back to the on-disk key, as for a missing keyring.
            assert!(claim_slot_in(&slots, DEFAULT, &key(0xB2)).is_err());
        }

        #[test]
        fn two_claims_at_once_never_both_take_the_default_account() {
            let dir = tempfile::tempdir().unwrap();
            let entries = Arc::new(Mutex::new(HashMap::new()));
            let start = Barrier::new(2);

            let slots: Vec<KeyringSlot> = std::thread::scope(|scope| {
                let claims: Vec<_> = [0xA1u8, 0xB2]
                    .into_iter()
                    .map(|byte| {
                        let slots = SharedSlots {
                            entries: entries.clone(),
                            lock_path: dir.path().join("keyring.lock"),
                        };
                        let start = &start;
                        scope.spawn(move || {
                            start.wait();
                            (byte, claim_slot_in(&slots, DEFAULT, &key(byte)).unwrap())
                        })
                    })
                    .collect();
                claims
                    .into_iter()
                    .map(|claim| {
                        let (byte, slot) = claim.join().unwrap();
                        let account = match &slot {
                            KeyringSlot::Default => DEFAULT,
                            KeyringSlot::Named(account) => account.as_str(),
                        };
                        assert_eq!(
                            entries.lock().unwrap().get(account),
                            Some(&enc(byte)),
                            "each vault finds its own key"
                        );
                        slot
                    })
                    .collect()
            });

            let defaults = slots.iter().filter(|s| **s == KeyringSlot::Default).count();
            assert_eq!(defaults, 1, "{slots:?}");
        }

        #[test]
        fn a_claim_without_the_lock_writes_nothing() {
            let slots = MemSlots {
                lock_fails: true,
                ..Default::default()
            };

            // The caller keeps the key on disk and tries again at the next start.
            assert!(claim_slot_in(&slots, DEFAULT, &key(0xB2)).is_err());
            assert_eq!(slots.writes.get(), 0);
        }

        #[test]
        fn a_release_without_the_lock_still_clears_this_vaults_key() {
            let slots = MemSlots {
                lock_fails: true,
                ..MemSlots::with(&[(DEFAULT, &enc(0xA1))])
            };

            // A key left in the keyring would open the vault without its new
            // master password.
            release_slot_in(&slots, DEFAULT, &key(0xA1));
            assert_eq!(slots.get(DEFAULT), None);
        }

        #[test]
        fn the_keyring_lock_keeps_a_second_holder_out_until_it_is_dropped() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("keyring.lock");

            let first = acquire_claim_lock(&path, Duration::ZERO).unwrap();
            let second = acquire_claim_lock(&path, Duration::from_millis(200));
            assert!(second.is_err(), "taken while held");

            // A child forked by another thread holds a copy of the descriptor
            // until it execs: the lock still ends with the guard.
            let inherited = first
                ._guard
                .downcast_ref::<HeldLock>()
                .expect("the keyring lock is a file lock")
                .0
                .try_clone()
                .unwrap();
            drop(first);
            assert!(acquire_claim_lock(&path, Duration::ZERO).is_ok());
            drop(inherited);
        }

        #[test]
        fn the_lock_lives_where_every_process_sharing_the_keyring_finds_it() {
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("run");
            let fallback = || Some(root.path().join("cache"));
            let app = runtime.join("app").join("com.aeroftp.AeroFTP");
            let id = || Some("com.aeroftp.AeroFTP".into());

            // No runtime folder: the fallback folder.
            assert_eq!(claim_lock_dir(None, None, fallback()), fallback());
            assert_eq!(
                claim_lock_dir(Some(runtime.clone()), None, fallback()),
                fallback()
            );
            assert_eq!(claim_lock_dir(None, None, None), None);

            std::fs::create_dir_all(&runtime).unwrap();
            assert_eq!(
                claim_lock_dir(Some(runtime.clone()), None, fallback()),
                Some(runtime.clone())
            );
            // A Flatpak without its per-app folder keeps the runtime folder.
            assert_eq!(
                claim_lock_dir(Some(runtime.clone()), id(), fallback()),
                Some(runtime.clone())
            );

            std::fs::create_dir_all(&app).unwrap();
            assert_eq!(
                claim_lock_dir(Some(runtime.clone()), id(), fallback()),
                Some(app)
            );
            assert_eq!(claim_lock_dir(None, id(), fallback()), fallback());
        }

        /// Another user can create a file in the shared /tmp before us and
        /// hold its lock, so on Linux the fallback is never the temporary folder.
        #[cfg(all(unix, not(target_os = "macos")))]
        #[test]
        fn the_linux_fallback_is_never_the_shared_temporary_folder() {
            assert_ne!(
                super::super::claim_lock_fallback_dir(),
                Some(std::env::temp_dir())
            );
        }

        #[test]
        fn earlier_versions_read_a_named_record_as_the_default_record() {
            let named = auto_keyring_bytes(KeyringSlot::Named(
                "vault-passphrase-dev-0123456789abcdef".into(),
            ));

            // Earlier versions parse these 12 bytes and ignore the rest.
            assert_eq!(&named[..12], b"AEROVKEY\x02\x02\x00\x00");
            assert_eq!(&named[12..16], b"SLOT");
        }

        #[test]
        fn a_malformed_slot_trailer_is_refused() {
            let base = b"AEROVKEY\x02\x02\x00\x00".to_vec();
            let with = |tail: &[u8]| [base.clone(), tail.to_vec()].concat();
            let named = |account: &str| {
                let mut tail = b"SLOT".to_vec();
                tail.push(account.len() as u8);
                tail.extend_from_slice(account.as_bytes());
                with(&tail)
            };

            for bad in [
                with(b"JUNK"),
                with(b"SLOT"),
                with(b"SLOT\x05abc"),
                named("other-app-secret"),
                named("vault-passphrase-../../x"),
                named("vault-passphrase-DEV"),
                named("vault-passphrase"),
            ] {
                assert!(
                    matches!(parse_slot(&bad), Err(CredentialError::InvalidKeyFile)),
                    "{:?}",
                    String::from_utf8_lossy(&bad)
                );
            }
            assert_eq!(parse_slot(&base).unwrap(), KeyringSlot::Default);
        }

        #[test]
        fn a_named_vault_loads_its_own_account_and_never_the_default() {
            let account = "vault-passphrase-dev-0123456789abcdef";
            let slots = MemSlots::with(&[(DEFAULT, &enc(0xA1)), (account, &enc(0xB2))]);

            let loaded =
                load_passphrase_in(&slots, &KeyringSlot::Named(account.into()), DEFAULT, None);

            assert_eq!(loaded.unwrap(), key(0xB2));
        }

        #[test]
        fn sandbox_adoption_fills_only_an_empty_account() {
            let native = "vault-passphrase";
            let sandbox = "vault-passphrase-flatpak";

            let empty = MemSlots::with(&[(native, &enc(0xA1))]);
            let loaded = load_passphrase_in(&empty, &KeyringSlot::Default, sandbox, Some(native));
            assert_eq!(loaded.unwrap(), key(0xA1));
            assert_eq!(empty.get(sandbox), Some(enc(0xA1)), "adopted");

            let occupied = MemSlots::with(&[(native, &enc(0xA1)), (sandbox, "not base64!")]);
            let loaded =
                load_passphrase_in(&occupied, &KeyringSlot::Default, sandbox, Some(native));
            assert_eq!(loaded.unwrap(), key(0xA1));
            assert_eq!(
                occupied.get(sandbox).as_deref(),
                Some("not base64!"),
                "left alone"
            );
        }

        #[test]
        fn releasing_clears_an_account_only_while_it_holds_this_vaults_key() {
            let slots = MemSlots::with(&[(DEFAULT, &enc(0xA1))]);

            release_slot_in(&slots, DEFAULT, &key(0xB2));
            assert_eq!(
                slots.get(DEFAULT),
                Some(enc(0xA1)),
                "another vault's key stays"
            );

            release_slot_in(&slots, DEFAULT, &key(0xA1));
            assert_eq!(slots.get(DEFAULT), None);
        }

        /// The keyring is written and cleared in one place each, behind the slot
        /// rules above, so a new direct write cannot bring the overwrite back.
        #[test]
        fn the_keyring_is_written_only_through_the_slot_rules() {
            let source = include_str!("credential_store.rs");
            let code = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
            assert_eq!(code.matches(".set_password(").count(), 1);
            assert_eq!(code.matches(".delete_credential(").count(), 1);
            assert_eq!(code.matches("keyring::Entry::new(").count(), 3);
            let impl_start = code.find("impl PassphraseSlots for OsKeyring").unwrap();
            let impl_end = impl_start + code[impl_start..].find("\n}\n").unwrap();
            for needle in [
                ".set_password(",
                ".delete_credential(",
                "keyring::Entry::new(",
            ] {
                for (at, _) in code.match_indices(needle) {
                    assert!(
                        (impl_start..impl_end).contains(&at),
                        "{needle} outside OsKeyring"
                    );
                }
            }
            for (needle, owners) in [
                (
                    "slots.write(",
                    &["fn claim_slot_in", "fn load_passphrase_in"][..],
                ),
                ("slots.delete(", &["fn release_slot_in"][..]),
            ] {
                for (at, _) in code.match_indices(needle) {
                    let owner = code[..at].rfind("\nfn ").map(|i| &code[i + 1..]).unwrap();
                    assert!(
                        owners.iter().any(|o| owner.starts_with(o)),
                        "{needle} in {}",
                        owner.lines().next().unwrap()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod vault_lock_tests {
    use super::*;
    use std::time::Duration;

    const KEY: [u8; 32] = [7u8; 32];
    const CHILD_DIR_ENV: &str = "AEROFTP_VAULT_LOCK_TEST_DIR";
    const CHILD_INDEX_ENV: &str = "AEROFTP_VAULT_LOCK_TEST_CHILD";
    const CHILDREN: usize = 4;
    const KEYS_PER_CHILD: usize = 25;

    fn new_vault(dir: &Path) -> PathBuf {
        let path = dir.join(VAULT_FILENAME);
        let guard = VaultWriteGuard::acquire(dir).unwrap();
        CredentialStore::create_empty_vault(&path, &KEY, &guard).unwrap();
        path
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".tmp"))
            .collect()
    }

    /// Several processes write different keys into one vault at once; the
    /// lock and the fresh read under it keep every write. Before the lock the
    /// processes shared `vault.tmp` and each rewrote the vault it had read
    /// earlier, so writes failed or were lost.
    #[test]
    fn concurrent_processes_keep_every_write() {
        if let (Ok(dir), Ok(index)) = (std::env::var(CHILD_DIR_ENV), std::env::var(CHILD_INDEX_ENV))
        {
            let store =
                CredentialStore::from_verified_key(&PathBuf::from(dir).join(VAULT_FILENAME), &KEY);
            for n in 0..KEYS_PER_CHILD {
                store
                    .store(&format!("child{index}_key{n}"), "secret")
                    .unwrap();
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = new_vault(dir.path());
        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..CHILDREN)
            .map(|index| {
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "credential_store::vault_lock_tests::concurrent_processes_keep_every_write",
                        "--test-threads=1",
                    ])
                    .env(CHILD_DIR_ENV, dir.path())
                    .env(CHILD_INDEX_ENV, index.to_string())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }
        let vault = CredentialStore::read_vault(&path).unwrap();
        for index in 0..CHILDREN {
            for n in 0..KEYS_PER_CHILD {
                assert!(
                    vault.entries.contains_key(&format!("child{index}_key{n}")),
                    "lost child{index}_key{n}"
                );
            }
        }
        assert_eq!(vault.entries.len(), CHILDREN * KEYS_PER_CHILD);
        assert!(leftovers(dir.path()).is_empty());
    }

    const ACCOUNT: &str = "vault-test-default";
    const PASSWORD: &str = "master-password-test";

    /// An in-memory keyring. `on_write` runs inside a claim, before the vault
    /// lock: what another process may do in the meantime.
    #[derive(Default)]
    struct FakeKeyring {
        entries: std::cell::RefCell<HashMap<String, String>>,
        writes: std::cell::Cell<usize>,
        on_write: Option<Box<dyn Fn()>>,
        /// Runs once, at the next read: what another process does while this
        /// one reads its passphrase.
        on_read: std::cell::RefCell<Option<Box<dyn Fn()>>>,
    }

    impl FakeKeyring {
        fn holds(&self, account: &str) -> Option<String> {
            self.entries.borrow().get(account).cloned()
        }
    }

    impl PassphraseSlots for FakeKeyring {
        fn read(&self, account: &str) -> SlotContent {
            let hook = self.on_read.borrow_mut().take();
            if let Some(hook) = hook {
                hook();
            }
            match self.entries.borrow().get(account) {
                Some(value) => SlotContent::Holds(Zeroizing::new(value.clone())),
                None => SlotContent::Empty,
            }
        }
        fn write(&self, account: &str, encoded: &str) -> Result<(), String> {
            self.writes.set(self.writes.get() + 1);
            self.entries
                .borrow_mut()
                .insert(account.to_string(), encoded.to_string());
            if let Some(on_write) = &self.on_write {
                on_write();
            }
            Ok(())
        }
        fn delete(&self, account: &str) {
            self.entries.borrow_mut().remove(account);
        }
        fn lock(&self) -> Result<ClaimLock, String> {
            assert!(
                !vault_guard_held(),
                "keyring claim lock taken under the vault lock (lock order)"
            );
            Ok(ClaimLock {
                _guard: Box::new(()),
            })
        }
    }

    /// A path a file cannot be renamed onto, on every platform.
    fn occupy_with_a_folder(path: &Path) {
        let _ = std::fs::remove_file(path);
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join("keep"), b"x").unwrap();
    }

    fn write_master_key(dir: &Path, passphrase: &[u8; PASSPHRASE_LEN]) -> Vec<u8> {
        let salt = [5u8; 32];
        let nonce = [6u8; 12];
        let key = crate::crypto::derive_key_strong(PASSWORD, &salt).unwrap();
        let encrypted_passphrase =
            crate::crypto::encrypt_aes_gcm(&key, &nonce, passphrase).unwrap();
        let file = VaultKeyFile {
            mode: VaultKeyMode::Master {
                salt,
                nonce,
                encrypted_passphrase,
            },
        };
        file.write(&VaultWriteGuard::acquire(dir).unwrap()).unwrap();
        file.to_bytes()
    }

    /// A master-mode vault.key with a salt of its own, so the wrong-password
    /// count of one test never reaches another (it is keyed by the salt).
    fn write_master_key_with_own_salt(dir: &Path) {
        let salt: [u8; 32] = crate::crypto::random_bytes(32).try_into().unwrap();
        let nonce = [6u8; 12];
        let key = crate::crypto::derive_key_strong(PASSWORD, &salt).unwrap();
        let encrypted_passphrase =
            crate::crypto::encrypt_aes_gcm(&key, &nonce, &[9u8; PASSPHRASE_LEN]).unwrap();
        VaultKeyFile {
            mode: VaultKeyMode::Master {
                salt,
                nonce,
                encrypted_passphrase,
            },
        }
        .write(&VaultWriteGuard::acquire(dir).unwrap())
        .unwrap();
    }

    fn check_password(dir: &Path, password: &str) -> Result<(), CredentialError> {
        VaultKeyFile::read_in(dir)?
            .decrypt_passphrase(password)
            .map(|_| ())
    }

    /// The CLI and the MCP server checked the master password with no
    /// throttle, which lived only in the GUI process. After
    /// five wrong passwords the next check waits, even with the right password,
    /// and disabling the password is held by the same count.
    #[test]
    fn five_wrong_master_passwords_hold_every_check_of_that_vault() {
        let dir = tempfile::tempdir().unwrap();
        write_master_key_with_own_salt(dir.path());
        for attempt in 1..=5 {
            assert!(
                matches!(
                    check_password(dir.path(), "wrong-password"),
                    Err(CredentialError::InvalidMasterPassword)
                ),
                "attempt {attempt} is checked"
            );
        }
        assert!(matches!(
            check_password(dir.path(), PASSWORD),
            Err(CredentialError::Throttled(secs)) if secs > 0 && secs <= THROTTLE_BASE_DELAY_SECS
        ));
        let keyring = FakeKeyring::default();
        assert!(matches!(
            CredentialStore::disable_master_password_in(&keyring, ACCOUNT, dir.path(), PASSWORD),
            Err(CredentialError::Throttled(_))
        ));
        assert!(matches!(
            VaultKeyFile::read_in(dir.path()).unwrap().mode,
            VaultKeyMode::Master { .. }
        ));

        let other = tempfile::tempdir().unwrap();
        write_master_key_with_own_salt(other.path());
        assert!(
            check_password(other.path(), PASSWORD).is_ok(),
            "another vault keeps its own count"
        );
    }

    /// The right password ends the count, so wrong passwords spread between
    /// successful unlocks never add up to a wait.
    #[test]
    fn the_right_master_password_ends_the_count() {
        let dir = tempfile::tempdir().unwrap();
        write_master_key_with_own_salt(dir.path());
        for _ in 0..3 {
            for _ in 1..THROTTLE_THRESHOLD {
                assert!(check_password(dir.path(), "wrong-password").is_err());
            }
            assert!(check_password(dir.path(), PASSWORD).is_ok());
        }
    }

    /// First run, vault.key cannot be written: nothing names the claimed
    /// account, so it is given back.
    #[test]
    fn a_first_run_without_vault_key_gives_the_account_back() {
        let dir = tempfile::tempdir().unwrap();
        occupy_with_a_folder(&dir.path().join(VAULTKEY_FILENAME));
        let keyring = FakeKeyring::default();
        let passphrase = [3u8; PASSPHRASE_LEN];
        assert!(
            CredentialStore::first_run_write_in(&keyring, ACCOUNT, dir.path(), &passphrase)
                .is_err()
        );
        assert_eq!(keyring.writes.get(), 1, "the account was claimed");
        assert_eq!(keyring.holds(ACCOUNT), None);
        assert!(!dir.path().join(VAULT_FILENAME).exists());
    }

    /// First run, vault.key written but vault.db not: the account keeps the
    /// passphrase vault.key names, and the next start creates vault.db.
    #[test]
    fn a_first_run_without_vault_db_keeps_the_account_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let vault_path = dir.path().join(VAULT_FILENAME);
        occupy_with_a_folder(&vault_path);
        let keyring = FakeKeyring::default();
        let passphrase = [4u8; PASSPHRASE_LEN];
        assert!(
            CredentialStore::first_run_write_in(&keyring, ACCOUNT, dir.path(), &passphrase)
                .is_err()
        );
        assert_eq!(
            keyring.holds(ACCOUNT).as_deref(),
            Some(BASE64.encode(passphrase).as_str())
        );
        assert!(matches!(
            VaultKeyFile::read_in(dir.path()).unwrap().mode,
            VaultKeyMode::AutoKeyring {
                slot: KeyringSlot::Default
            }
        ));
        // The cause goes away (a full disk freed): the next start recovers.
        std::fs::remove_dir_all(&vault_path).unwrap();
        let (path, vault_key) =
            CredentialStore::verify_auto_keyring_in(&keyring, ACCOUNT, None, dir.path()).unwrap();
        assert_eq!(path, vault_path);
        assert_eq!(
            vault_key,
            crate::crypto::derive_from_passphrase(&passphrase)
        );
        assert!(vault_path.is_file());
    }

    #[test]
    fn disabling_the_master_password_keeps_the_claimed_account() {
        let dir = tempfile::tempdir().unwrap();
        let passphrase = [8u8; PASSPHRASE_LEN];
        write_master_key(dir.path(), &passphrase);
        let keyring = FakeKeyring::default();
        CredentialStore::disable_master_password_in(&keyring, ACCOUNT, dir.path(), PASSWORD)
            .unwrap();
        assert_eq!(
            keyring.holds(ACCOUNT).as_deref(),
            Some(BASE64.encode(passphrase).as_str())
        );
        assert!(matches!(
            VaultKeyFile::read_in(dir.path()).unwrap().mode,
            VaultKeyMode::AutoKeyring { .. }
        ));
    }

    /// Another process changes vault.key between the claim and the lock: the
    /// disable stops, writes nothing and gives the claimed account back.
    #[test]
    fn disabling_the_master_password_gives_the_account_back_when_vault_key_changed() {
        let dir = tempfile::tempdir().unwrap();
        write_master_key(dir.path(), &[8u8; PASSPHRASE_LEN]);
        let other_dir = dir.path().to_path_buf();
        let other = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let other_bytes = other.clone();
        let keyring = FakeKeyring {
            on_write: Some(Box::new(move || {
                *other_bytes.borrow_mut() = write_master_key(&other_dir, &[9u8; PASSPHRASE_LEN]);
            })),
            ..FakeKeyring::default()
        };
        let err =
            CredentialStore::disable_master_password_in(&keyring, ACCOUNT, dir.path(), PASSWORD)
                .unwrap_err();
        assert!(err.to_string().contains("vault.key changed"), "{err}");
        assert_eq!(keyring.writes.get(), 1, "the account was claimed");
        assert_eq!(keyring.holds(ACCOUNT), None);
        assert_eq!(
            std::fs::read(dir.path().join(VAULTKEY_FILENAME)).unwrap(),
            *other.borrow()
        );
    }

    /// vault.key cannot be read again under the lock: the disable fails and
    /// gives the claimed account back.
    #[test]
    fn disabling_the_master_password_gives_the_account_back_when_vault_key_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        write_master_key(dir.path(), &[8u8; PASSPHRASE_LEN]);
        let key_path = dir.path().join(VAULTKEY_FILENAME);
        let keyring = FakeKeyring {
            on_write: Some(Box::new(move || occupy_with_a_folder(&key_path))),
            ..FakeKeyring::default()
        };
        assert!(CredentialStore::disable_master_password_in(
            &keyring,
            ACCOUNT,
            dir.path(),
            PASSWORD
        )
        .is_err());
        assert_eq!(keyring.writes.get(), 1, "the account was claimed");
        assert_eq!(keyring.holds(ACCOUNT), None);
    }

    fn write_legacy_key(dir: &Path, passphrase: &[u8; PASSPHRASE_LEN]) -> VaultKeyFile {
        let file = VaultKeyFile {
            mode: VaultKeyMode::LegacyAuto {
                passphrase: *passphrase,
            },
        };
        file.write(&VaultWriteGuard::acquire(dir).unwrap()).unwrap();
        file
    }

    #[test]
    fn the_legacy_key_moves_into_the_claimed_account() {
        let dir = tempfile::tempdir().unwrap();
        let passphrase = [10u8; PASSPHRASE_LEN];
        let read = write_legacy_key(dir.path(), &passphrase);
        let keyring = FakeKeyring::default();
        let migration = CredentialStore::migrate_legacy_key_in(
            &keyring,
            ACCOUNT,
            dir.path(),
            &read,
            &passphrase,
        )
        .unwrap();
        assert!(matches!(migration, LegacyKeyMigration::Migrated(_)));
        assert_eq!(
            keyring.holds(ACCOUNT).as_deref(),
            Some(BASE64.encode(passphrase).as_str())
        );
        assert!(matches!(
            VaultKeyFile::read_in(dir.path()).unwrap().mode,
            VaultKeyMode::AutoKeyring {
                slot: KeyringSlot::Default
            }
        ));
    }

    /// A master password enabled by another process while this one waited for
    /// the lock stays: the migration writes nothing and gives the account back.
    #[test]
    fn the_legacy_migration_leaves_a_master_password_set_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let passphrase = [10u8; PASSPHRASE_LEN];
        let read = write_legacy_key(dir.path(), &passphrase);
        let other_dir = dir.path().to_path_buf();
        let master = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let master_bytes = master.clone();
        let keyring = FakeKeyring {
            on_write: Some(Box::new(move || {
                *master_bytes.borrow_mut() = write_master_key(&other_dir, &passphrase);
            })),
            ..FakeKeyring::default()
        };
        let migration = CredentialStore::migrate_legacy_key_in(
            &keyring,
            ACCOUNT,
            dir.path(),
            &read,
            &passphrase,
        )
        .unwrap();
        assert!(matches!(migration, LegacyKeyMigration::Changed));
        assert_eq!(keyring.writes.get(), 1, "the account was claimed");
        assert_eq!(keyring.holds(ACCOUNT), None);
        assert_eq!(
            std::fs::read(dir.path().join(VAULTKEY_FILENAME)).unwrap(),
            *master.borrow()
        );
    }

    #[test]
    fn the_legacy_migration_gives_the_account_back_when_vault_key_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let passphrase = [10u8; PASSPHRASE_LEN];
        let read = write_legacy_key(dir.path(), &passphrase);
        let key_path = dir.path().join(VAULTKEY_FILENAME);
        let keyring = FakeKeyring {
            on_write: Some(Box::new(move || occupy_with_a_folder(&key_path))),
            ..FakeKeyring::default()
        };
        assert!(CredentialStore::migrate_legacy_key_in(
            &keyring,
            ACCOUNT,
            dir.path(),
            &read,
            &passphrase,
        )
        .is_err());
        assert_eq!(keyring.writes.get(), 1, "the account was claimed");
        assert_eq!(keyring.holds(ACCOUNT), None);
    }

    /// CR1: writes queued in one process behind a vault another process holds
    /// each give up after one wait, not after the waits of those before them.
    #[test]
    fn queued_writers_share_one_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let holder = lock_file_waiting(&dir.path().join(VAULT_LOCK_FILENAME), Duration::ZERO)
            .ok()
            .unwrap();
        // Queued behind the first, a second writer would give up after two
        // waits. Half a wait above one is the margin a busy runner gets, and
        // a second wait is still past it.
        let wait = Duration::from_secs(1);
        let bound = wait * 3 / 2;
        let started = std::time::Instant::now();
        let writers: Vec<_> = (0..2)
            .map(|_| {
                let dir = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    let began = std::time::Instant::now();
                    let refused = VaultWriteGuard::acquire_waiting(&dir, wait).is_err();
                    (refused, began.elapsed())
                })
            })
            .collect();
        for writer in writers {
            let (refused, took) = writer.join().unwrap();
            assert!(refused);
            assert!(took < bound, "{took:?}");
        }
        assert!(started.elapsed() < bound, "{:?}", started.elapsed());
        drop(holder);
    }

    /// CR2: a permission failure after vault.key was renamed into place does
    /// not undo the first run: the account keeps the passphrase vault.key names.
    #[test]
    fn a_permission_failure_after_the_rename_keeps_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = FakeKeyring::default();
        let passphrase = [15u8; PASSPHRASE_LEN];
        SECURE_FAILS_FOR.with(|name| *name.borrow_mut() = Some(VAULTKEY_FILENAME.to_string()));
        let written =
            CredentialStore::first_run_write_in(&keyring, ACCOUNT, dir.path(), &passphrase);
        SECURE_FAILS_FOR.with(|name| *name.borrow_mut() = None);
        assert!(written.unwrap().is_some());
        assert_eq!(
            keyring.holds(ACCOUNT).as_deref(),
            Some(BASE64.encode(passphrase).as_str())
        );
        assert!(matches!(
            VaultKeyFile::read_in(dir.path()).unwrap().mode,
            VaultKeyMode::AutoKeyring { .. }
        ));
    }

    /// F1: a vault another process created while this first run waited (a
    /// master password set up from the GUI) is left alone.
    #[test]
    fn a_first_run_leaves_a_vault_created_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let existing = write_master_key(dir.path(), &[13u8; PASSPHRASE_LEN]);
        let keyring = FakeKeyring::default();
        let written = CredentialStore::first_run_write_in(
            &keyring,
            ACCOUNT,
            dir.path(),
            &[14u8; PASSPHRASE_LEN],
        )
        .unwrap();
        assert!(written.is_none());
        assert_eq!(keyring.writes.get(), 1, "the account was claimed");
        assert_eq!(keyring.holds(ACCOUNT), None);
        assert_eq!(
            std::fs::read(dir.path().join(VAULTKEY_FILENAME)).unwrap(),
            existing
        );
        assert!(!dir.path().join(VAULT_FILENAME).exists());
    }

    #[test]
    fn enabling_the_master_password_gives_the_account_back_after_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = FakeKeyring::default();
        let passphrase = [11u8; PASSPHRASE_LEN];
        CredentialStore::first_run_write_in(&keyring, ACCOUNT, dir.path(), &passphrase)
            .unwrap()
            .unwrap();
        CredentialStore::enable_master_password_in(&keyring, ACCOUNT, None, dir.path(), PASSWORD)
            .unwrap();
        assert!(matches!(
            VaultKeyFile::read_in(dir.path()).unwrap().mode,
            VaultKeyMode::Master { .. }
        ));
        assert_eq!(keyring.holds(ACCOUNT), None);
    }

    /// CR3: the keyring read and Argon2 run before the vault lock; when
    /// another process changes vault.key meanwhile, nothing is written and the
    /// account keeps the passphrase the vault still reads.
    #[test]
    fn enabling_the_master_password_writes_nothing_when_vault_key_changed() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = FakeKeyring::default();
        let passphrase = [11u8; PASSPHRASE_LEN];
        CredentialStore::first_run_write_in(&keyring, ACCOUNT, dir.path(), &passphrase)
            .unwrap()
            .unwrap();
        let other_dir = dir.path().to_path_buf();
        let other = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let other_bytes = other.clone();
        *keyring.on_read.borrow_mut() = Some(Box::new(move || {
            *other_bytes.borrow_mut() = write_master_key(&other_dir, &[12u8; PASSPHRASE_LEN]);
        }));
        let err = CredentialStore::enable_master_password_in(
            &keyring,
            ACCOUNT,
            None,
            dir.path(),
            PASSWORD,
        )
        .unwrap_err();
        assert!(err.to_string().contains("try again"), "{err}");
        assert_eq!(
            std::fs::read(dir.path().join(VAULTKEY_FILENAME)).unwrap(),
            *other.borrow()
        );
        assert_eq!(
            keyring.holds(ACCOUNT).as_deref(),
            Some(BASE64.encode(passphrase).as_str())
        );
    }

    /// CR4: a handle whose key is stale after another process reset and
    /// re-initialised the vault cannot write into the new one.
    #[test]
    fn a_stale_key_cannot_write_into_a_reinitialised_vault() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILENAME);
        CredentialStore::write_test_vault(&path, &[1u8; 32]);
        let stale = CredentialStore::from_verified_key(&path, &[1u8; 32]);
        stale.store("before_reset", "old").unwrap();
        // Another process resets the vault and creates a new one.
        std::fs::remove_file(&path).unwrap();
        CredentialStore::write_test_vault(&path, &[2u8; 32]);
        let fresh = CredentialStore::from_verified_key(&path, &[2u8; 32]);
        fresh.store("after_reset", "new").unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(stale.store("after_reset", "stale").is_err());
        assert!(stale.store("another", "stale").is_err());
        assert!(stale.delete("after_reset").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(fresh.get("after_reset").unwrap(), "new");
    }

    /// CR4: the token check costs one AES-GCM decryption with the key already
    /// derived, no key derivation. Run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn the_token_check_costs_no_key_derivation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILENAME);
        CredentialStore::write_test_vault(&path, &KEY);
        let vault = CredentialStore::read_vault(&path).unwrap();
        let rounds = 10_000u32;
        let started = std::time::Instant::now();
        for _ in 0..rounds {
            CredentialStore::ensure_vault_opens_with(&vault, &KEY).unwrap();
        }
        let per_check = started.elapsed() / rounds;
        let started = std::time::Instant::now();
        let _ = crate::crypto::derive_key_strong(PASSWORD, &[5u8; 32]).unwrap();
        let argon2 = started.elapsed();
        println!("token check {per_check:?} per write; one Argon2 (test profile) {argon2:?}");
    }

    /// A missing vault.db is created only for the vault.key its key came
    /// from: after another process wrote a new vault.key and stopped before
    /// its database, the old key creates nothing the new one cannot open.
    #[test]
    fn a_missing_database_is_created_only_for_the_key_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VAULT_FILENAME);
        let first = write_legacy_key(dir.path(), &[20u8; PASSPHRASE_LEN]).to_bytes();
        let second = write_legacy_key(dir.path(), &[21u8; PASSPHRASE_LEN]).to_bytes();
        let err =
            CredentialStore::create_empty_vault_if_absent(&path, &KEY, Some(&first)).unwrap_err();
        assert!(CredentialStore::is_key_changed(&err), "{err}");
        assert!(!path.exists());
        assert!(
            CredentialStore::create_empty_vault_if_absent(&path, &KEY, None).is_err(),
            "a key file appeared"
        );
        CredentialStore::create_empty_vault_if_absent(&path, &KEY, Some(&second)).unwrap();
        assert!(path.is_file());
    }

    /// The open of a keyring vault whose vault.db is missing: when vault.key
    /// is replaced while the passphrase is read, no database is created and
    /// the open says to try again.
    #[test]
    fn opening_creates_no_database_for_a_replaced_vault_key() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = FakeKeyring::default();
        let passphrase = [22u8; PASSPHRASE_LEN];
        CredentialStore::first_run_write_in(&keyring, ACCOUNT, dir.path(), &passphrase)
            .unwrap()
            .unwrap();
        let vault_path = dir.path().join(VAULT_FILENAME);
        std::fs::remove_file(&vault_path).unwrap();
        let other_dir = dir.path().to_path_buf();
        *keyring.on_read.borrow_mut() = Some(Box::new(move || {
            write_master_key(&other_dir, &[23u8; PASSPHRASE_LEN]);
        }));
        let err = CredentialStore::verify_auto_keyring_in(&keyring, ACCOUNT, None, dir.path())
            .unwrap_err();
        assert!(CredentialStore::is_key_changed(&err), "{err}");
        assert!(!vault_path.exists());
    }

    /// A keyring open that meets a vault.key changed to another mode opens
    /// with what that file says: a master-password file stops it (try again,
    /// nothing created), an on-disk key opens with its own passphrase.
    #[test]
    fn opening_follows_the_mode_vault_key_has_now() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = FakeKeyring::default();
        CredentialStore::first_run_write_in(&keyring, ACCOUNT, dir.path(), &[24u8; PASSPHRASE_LEN])
            .unwrap()
            .unwrap();
        let vault_path = dir.path().join(VAULT_FILENAME);
        std::fs::remove_file(&vault_path).unwrap();
        write_master_key(dir.path(), &[25u8; PASSPHRASE_LEN]);
        let err = CredentialStore::verify_auto_keyring_in(&keyring, ACCOUNT, None, dir.path())
            .unwrap_err();
        assert!(CredentialStore::is_key_changed(&err), "{err}");
        assert!(!vault_path.exists());

        let on_disk = [26u8; PASSPHRASE_LEN];
        write_legacy_key(dir.path(), &on_disk);
        let (path, vault_key) =
            CredentialStore::verify_auto_keyring_in(&keyring, ACCOUNT, None, dir.path()).unwrap();
        assert_eq!(path, vault_path);
        assert_eq!(vault_key, crate::crypto::derive_from_passphrase(&on_disk));
    }

    /// Every file of `dir` with its bytes.
    fn files_of(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                (name, std::fs::read(entry.path()).unwrap())
            })
            .collect()
    }

    /// An opening that only reads uses the key still in vault.key from there:
    /// no file changes or appears, and the keyring stays empty. The ordinary
    /// migration then still finds the key and moves it.
    #[test]
    fn opening_to_read_leaves_an_on_disk_key_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let passphrase = [27u8; PASSPHRASE_LEN];
        let expected = crate::crypto::derive_from_passphrase(&passphrase);
        write_legacy_key(dir.path(), &passphrase);
        let keyring = FakeKeyring::default();

        // No vault.db: refused, not created.
        let before = files_of(dir.path());
        assert!(
            CredentialStore::verify_auto_to_read_in(&keyring, ACCOUNT, None, dir.path()).is_err()
        );
        assert_eq!(files_of(dir.path()), before);

        CredentialStore::write_test_vault(&dir.path().join(VAULT_FILENAME), &expected);
        let before = files_of(dir.path());
        let (path, vault_key) =
            CredentialStore::verify_auto_to_read_in(&keyring, ACCOUNT, None, dir.path()).unwrap();
        assert_eq!(path, dir.path().join(VAULT_FILENAME));
        assert_eq!(vault_key, expected);
        assert_eq!(files_of(dir.path()), before);
        assert_eq!(keyring.writes.get(), 0);

        let key_file = VaultKeyFile::read_in(dir.path()).unwrap();
        assert!(matches!(
            CredentialStore::migrate_legacy_key_in(
                &keyring,
                ACCOUNT,
                dir.path(),
                &key_file,
                &passphrase
            )
            .unwrap(),
            LegacyKeyMigration::Migrated(_)
        ));
        assert_eq!(keyring.writes.get(), 1);
        let migrated = files_of(dir.path());
        assert_ne!(migrated, before);
        let (_, vault_key) =
            CredentialStore::verify_auto_to_read_in(&keyring, ACCOUNT, None, dir.path()).unwrap();
        assert_eq!(vault_key, expected);
        assert_eq!(files_of(dir.path()), migrated);
        assert_eq!(keyring.writes.get(), 1);
    }

    /// A sandboxed install that still finds its key in the native account
    /// reads it there and does not copy it into its own account yet.
    #[test]
    fn opening_to_read_does_not_adopt_the_native_account() {
        const NATIVE: &str = "vault-test-native";
        let dir = tempfile::tempdir().unwrap();
        let passphrase = [28u8; PASSPHRASE_LEN];
        let expected = crate::crypto::derive_from_passphrase(&passphrase);
        VaultKeyFile {
            mode: VaultKeyMode::AutoKeyring {
                slot: KeyringSlot::Default,
            },
        }
        .write(&VaultWriteGuard::acquire(dir.path()).unwrap())
        .unwrap();
        CredentialStore::write_test_vault(&dir.path().join(VAULT_FILENAME), &expected);
        let keyring = FakeKeyring::default();
        keyring
            .entries
            .borrow_mut()
            .insert(NATIVE.to_string(), BASE64.encode(passphrase));

        let (_, vault_key) =
            CredentialStore::verify_auto_to_read_in(&keyring, ACCOUNT, Some(NATIVE), dir.path())
                .unwrap();
        assert_eq!(vault_key, expected);
        assert_eq!(keyring.holds(ACCOUNT), None);

        CredentialStore::verify_auto_keyring_in(&keyring, ACCOUNT, Some(NATIVE), dir.path())
            .unwrap();
        assert!(keyring.holds(ACCOUNT).is_some());
    }

    #[test]
    fn every_write_has_its_own_temporary() {
        let dir = Path::new("/config");
        let db = vault_temporary(&dir.join(VAULT_FILENAME));
        let db_again = vault_temporary(&dir.join(VAULT_FILENAME));
        let key = vault_temporary(&dir.join(VAULTKEY_FILENAME));
        assert_ne!(db, db_again);
        assert_ne!(db, key);
        for path in [&db, &db_again, &key] {
            assert_eq!(path.parent(), Some(dir));
            assert!(is_vault_temporary(
                path.file_name().unwrap().to_str().unwrap()
            ));
        }
        for other in [
            "vault.tmp",
            "vault.db",
            "vault.db.lock",
            "vault.db.12.tmp",
            "vault.db.x1.0123456789abcdef.tmp",
            "vault.db.12.0123456789abcdeg.tmp",
            "vault.db.12.0123456789abcdef.tmp.bak",
            "user_partitions.db.12.0123456789abcdef.tmp",
        ] {
            assert!(!is_vault_temporary(other), "{other}");
        }
    }

    #[test]
    fn a_held_lock_makes_a_writer_fail_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = new_vault(dir.path());
        let before = std::fs::read(&path).unwrap();
        // Another holder: a separate open file description, as another process.
        let holder = lock_file_waiting(&dir.path().join(VAULT_LOCK_FILENAME), Duration::ZERO)
            .ok()
            .unwrap();
        let started = std::time::Instant::now();
        let err = VaultWriteGuard::acquire_waiting(dir.path(), Duration::from_millis(200))
            .err()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(
            matches!(&err, CredentialError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(holder);
        // Not ZERO: the in-process mutex shares the deadline, and parallel
        // tests hold it for a moment.
        assert!(VaultWriteGuard::acquire_waiting(dir.path(), Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn the_lock_removes_orphaned_temporaries_only() {
        let dir = tempfile::tempdir().unwrap();
        let orphans = [
            "vault.db.4242.0123456789abcdef.tmp",
            "vault.key.7.fedcba9876543210.tmp",
        ];
        let kept = ["vault.tmp", "vault.db.x.tmp", "notes.0123456789abcdef.tmp"];
        for name in orphans.iter().chain(kept.iter()) {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let _guard = VaultWriteGuard::acquire(dir.path()).unwrap();
        for name in orphans {
            assert!(!dir.path().join(name).exists(), "{name}");
        }
        for name in kept {
            assert!(dir.path().join(name).exists(), "{name}");
        }
    }

    #[test]
    fn a_write_outside_the_locked_folder_is_refused() {
        let locked = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let guard = VaultWriteGuard::acquire(locked.path()).unwrap();
        assert!(write_atomically(&other.path().join(VAULT_FILENAME), b"{}", &guard).is_err());
        assert!(!other.path().join(VAULT_FILENAME).exists());
    }

    #[test]
    fn create_if_absent_keeps_an_existing_vault() {
        let dir = tempfile::tempdir().unwrap();
        let path = new_vault(dir.path());
        let store = CredentialStore::from_verified_key(&path, &KEY);
        store.store("kept", "value").unwrap();
        CredentialStore::create_empty_vault_if_absent(&path, &KEY, None).unwrap();
        assert_eq!(store.get("kept").unwrap(), "value");
    }

    /// The token refreshes inside providers write the vault through
    /// `off_async_worker`; a refresh that calls the synchronous write directly
    /// again fails here.
    #[test]
    fn provider_token_refreshes_write_off_the_async_worker() {
        fn body<'a>(source: &'a str, signature: &str) -> &'a str {
            let start = source
                .find(signature)
                .unwrap_or_else(|| panic!("{signature} not found"));
            let rest = &source[start..];
            &rest[..rest.find("\n    }\n").unwrap()]
        }
        /// `source` with every comment, string and character literal blanked
        /// out, byte for byte, so offsets stay where they were.
        fn code_only(source: &str) -> String {
            let bytes = source.as_bytes();
            let mut out = bytes.to_vec();
            let mut at = 0;
            let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
                for byte in &mut out[from..to] {
                    if *byte != b'\n' {
                        *byte = b' ';
                    }
                }
            };
            while at < bytes.len() {
                let rest = &bytes[at..];
                if rest.starts_with(b"//") {
                    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
                    blank(&mut out, at, at + end);
                    at += end;
                } else if rest.starts_with(b"/*") {
                    // Block comments nest in Rust: the comment ends at the
                    // `*/` that closes the first `/*`.
                    let mut depth = 0;
                    let mut end = 0;
                    while end < rest.len() {
                        if rest[end..].starts_with(b"/*") {
                            depth += 1;
                            end += 2;
                        } else if rest[end..].starts_with(b"*/") {
                            depth -= 1;
                            end += 2;
                            if depth == 0 {
                                break;
                            }
                        } else {
                            end += 1;
                        }
                    }
                    blank(&mut out, at, at + end);
                    at += end;
                } else if rest[0] == b'r' && rest.get(1).is_some_and(|&b| b == b'"' || b == b'#') {
                    let hashes = rest[1..].iter().take_while(|&&b| b == b'#').count();
                    if rest.get(1 + hashes) != Some(&b'"') {
                        at += 1;
                        continue;
                    }
                    let close = format!("\"{}", "#".repeat(hashes));
                    let end = source[at + 2 + hashes..]
                        .find(&close)
                        .map_or(rest.len(), |e| 2 + hashes + e + close.len());
                    blank(&mut out, at, at + end);
                    at += end;
                } else if rest[0] == b'"' {
                    let mut end = 1;
                    while end < rest.len() && rest[end] != b'"' {
                        end += if rest[end] == b'\\' { 2 } else { 1 };
                    }
                    let end = (end + 1).min(rest.len());
                    blank(&mut out, at, at + end);
                    at += end;
                } else if rest[0] == b'\'' {
                    // A character literal ('x', '\n', '\''), not a lifetime.
                    let len = if rest.get(1) == Some(&b'\\') {
                        rest[2..].iter().position(|&b| b == b'\'').map(|e| e + 3)
                    } else {
                        let width = source[at + 1..].chars().next().map_or(1, char::len_utf8);
                        (rest.get(1 + width) == Some(&b'\'')).then_some(width + 2)
                    };
                    match len {
                        Some(len) => {
                            blank(&mut out, at, at + len);
                            at += len;
                        }
                        None => at += 1,
                    }
                } else {
                    at += 1;
                }
            }
            String::from_utf8(out).expect("blanked source")
        }
        /// Where the body of the closure handed to each `off_async_worker(`
        /// call in `source` lies, after its `||`, parentheses matched, in the
        /// code alone: what runs off the worker. An argument that is not a
        /// closure (a value computed on the calling thread) has no body.
        fn worker_spans(source: &str) -> Vec<std::ops::Range<usize>> {
            let code = code_only(source);
            code.match_indices("off_async_worker(")
                .filter_map(|(call, name)| {
                    let open = call + name.len() - 1;
                    let argument = code[open + 1..].trim_start();
                    let argument = argument
                        .strip_prefix("move")
                        .map_or(argument, str::trim_start);
                    let body = argument.strip_prefix("||")?;
                    let start = code.len() - body.len();
                    let mut depth = 1;
                    for (at, c) in code[open + 1..].char_indices() {
                        match c {
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    return Some(start..open + 1 + at);
                                }
                            }
                            _ => {}
                        }
                    }
                    panic!("unbalanced off_async_worker call")
                })
                .collect()
        }
        /// How many times `call` appears in the code of `source`, and how many
        /// of them run off the worker: comments and strings are no calls.
        fn calls(source: &str, call: &str) -> (usize, usize) {
            let code = code_only(source);
            let spans = worker_spans(source);
            let all = code.matches(call).count();
            let off = code
                .match_indices(call)
                .filter(|(at, _)| spans.iter().any(|span| span.contains(at)))
                .count();
            (all, off)
        }
        // The count: a name in a string or in a nested comment is no call,
        // and a real call on the calling thread is still one.
        let clock = "deletion_clock()";
        assert_eq!(
            calls(
                "off_async_worker(|| deletion_clock()); log(\"deletion_clock()\")",
                clock
            ),
            (1, 1)
        );
        assert_eq!(
            calls(
                "/* a /* b */ deletion_clock() */ off_async_worker(|| deletion_clock())",
                clock
            ),
            (1, 1)
        );
        assert_eq!(
            calls(
                "deletion_clock(); off_async_worker(|| deletion_clock())",
                clock
            ),
            (2, 1)
        );
        // The scanner itself: a value computed before the closure is not off
        // the worker, and a parenthesis in a comment or a string is not code.
        assert!(worker_spans("off_async_worker({ let r = read(); move || r })").is_empty());
        let commented = "off_async_worker(|| { // (\n read() })\nafter()";
        let spans = worker_spans(commented);
        assert_eq!(spans.len(), 1);
        assert!(spans[0].contains(&commented.find("read").unwrap()));
        assert!(!spans[0].contains(&commented.find("after").unwrap()));
        let quoted = "off_async_worker(|| log(\")\")); after()";
        let spans = worker_spans(quoted);
        assert!(!spans[0].contains(&quoted.find("after").unwrap()));
        let oauth = include_str!("providers/oauth2.rs");
        let refresh = body(oauth, "pub async fn refresh_tokens(");
        assert!(
            refresh.contains("off_async_worker("),
            "oauth2 refresh_tokens"
        );
        assert!(
            !refresh.contains("\n        self.store_tokens("),
            "oauth2 refresh_tokens"
        );
        // `inner` is the call without its arguments, so renaming an argument
        // keeps the property: only the wrapper makes the call.
        for (source, signature, inner) in [
            (
                include_str!("providers/jottacloud.rs"),
                "fn persist_refresh_token(&self) {",
                "self.persist_refresh_token_now(",
            ),
            (
                include_str!("providers/mega_native.rs"),
                "fn persist_session(&self) -> Result<(), ProviderError> {",
                "self.persist_session_now(",
            ),
        ] {
            let wrapper = body(source, signature);
            assert!(wrapper.contains("off_async_worker("), "{signature}");
            // The call is the closure handed to the worker, not a call made
            // before it on the async thread.
            assert!(
                wrapper.contains(&format!("off_async_worker(|| {inner}")),
                "{signature}"
            );
            assert_eq!(
                source.matches(inner).count(),
                1,
                "{inner} is called only by its wrapper"
            );
        }
        // The Jottacloud wrapper reads nothing itself: the deletion checks are
        // in the body it hands to the worker.
        let jotta = include_str!("providers/jottacloud.rs");
        let wrapper = body(jotta, "fn persist_refresh_token(&self) {");
        for read in ["chain_deletions", "DELETED_CHAINS", "PENDING_ROTATIONS"] {
            assert!(
                !wrapper.contains(read),
                "persist_refresh_token reads {read}"
            );
        }
        // A connection's reads of the partition database and the vault run off
        // the worker: every call of each is the closure handed to it.
        for (signature, expected) in [
            (
                "async fn connect(&mut self) -> Result<(), ProviderError> {",
                &["self.bind_credential_owner()", "self.begin_login_chain()"][..],
            ),
            (
                "async fn try_connect_with_refresh(&mut self) -> Result<bool, ProviderError> {",
                &[
                    "self.bind_credential_owner()",
                    "self.note_chain_generations()",
                    "Self::load_refresh_chain(",
                    "Self::stored_token_now(",
                    "delete_user_credential_where(",
                    "deletion_clock()",
                ][..],
            ),
        ] {
            let connection = body(jotta, signature);
            for call in expected {
                let (all, off) = calls(connection, call);
                assert!(all > 0, "{signature}: {call} not found");
                assert_eq!(off, all, "{signature}: {call} runs on the async worker");
            }
        }
        let proton = include_str!("providers/proton_native/vault.rs");
        let save = body(proton, "fn save(&self, tokens: &SessionTokens) {");
        // The write is inside the closure handed to the worker, never before
        // or after it.
        assert_eq!(save.matches("save_refreshed(").count(), 1, "proton save");
        let at = save.find("save_refreshed(").unwrap();
        assert!(
            worker_spans(save).iter().any(|span| span.contains(&at)),
            "proton save writes outside the worker closure"
        );
    }

    #[test]
    fn off_async_worker_runs_inline_without_a_multi_thread_runtime() {
        assert_eq!(off_async_worker(|| 7), 7);
        let current = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(current.block_on(async { off_async_worker(|| 8) }), 8);
    }

    #[test]
    fn off_async_worker_hands_a_multi_thread_worker_back() {
        // Bounded by a thread of its own: a write that blocked the only worker
        // in place drives no timer, so no timeout inside the runtime could.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_time()
                .build()
                .unwrap();
            let times = runtime.block_on(async {
                // With one worker, a write that blocked it in place would
                // starve this task; block_in_place hands the other task to a
                // new worker. When each began and ended: the ticker must come
                // due after the write began and before it ended, which a
                // ticker done before the write started would not show.
                let started = std::sync::Arc::new(std::sync::Mutex::new(None));
                let ticker = tokio::spawn(async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    std::time::Instant::now()
                });
                let mark = started.clone();
                let ran = tokio::spawn(async move {
                    off_async_worker(move || {
                        *mark.lock().unwrap() = Some(std::time::Instant::now());
                        std::thread::sleep(Duration::from_millis(200));
                    });
                    std::time::Instant::now()
                });
                let ticked = ticker.await.unwrap();
                let written = ran.await.unwrap();
                let started = started.lock().unwrap().expect("the write ran");
                (started, ticked, written)
            });
            let _ = done.send(times);
        });
        let (started, ticked, written) = finished
            .recv_timeout(Duration::from_secs(5))
            .expect("the runtime finished");
        assert!(started < ticked, "the other task ran after the write began");
        assert!(
            ticked < written,
            "the other task ran while the write waited"
        );
    }

    /// No vault writer may bypass the unique temporaries again.
    #[test]
    fn no_shared_temporary_is_left_in_the_vault_code() {
        let source = include_str!("credential_store.rs");
        let code = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        assert!(!code.contains("with_extension(\"tmp\")"));
    }

    /// M06 and M15 for the eager pass (review on #1712): `cli_update_server_
    /// profiles_for_user` runs `init_or_migrate_cli` before its authorized
    /// commit, and that runs the eager credential migration. A store reopened
    /// for the write is bound to a session that can end between any two steps
    /// of that pass, so it runs no pass: after a lock nothing is copied or
    /// deleted and the write is refused; with the session open the write
    /// commits and the pass waits for an unbound store, which runs it.
    #[test]
    fn a_deferred_profile_write_migrates_nothing_after_the_vault_locks() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "credential_store::vault_lock_tests::a_deferred_profile_write_migrates_nothing_after_the_vault_locks",
        ) {
            return;
        }
        use crate::user_partitions as users;
        let _env = crate::test_env::lock();
        let _guard = users::test_lock();
        const MASTER: &str = "synthetic eager migration lock fixture";
        const TOKEN_KEY: &str = "jottacloud_refresh_srv_tok";
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password(MASTER).unwrap();
        CredentialStore::unlock_with_master(MASTER, None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        users::init_or_migrate_cli(&store).unwrap();
        // A device-wrapped account of its own, holding one profile whose
        // legacy token lives in the vault only, as before the migration.
        let other = users::cli_create_user(&store, "other", None, None, None)
            .unwrap()
            .id;
        users::cli_update_server_profiles_for_user(&store, other, |list| {
            list.push(serde_json::json!({
                "id": "srv_tok", "name": "tok", "providerId": "jottacloud",
                "protocol": "jottacloud",
            }));
            true
        })
        .unwrap();
        store.store(TOKEN_KEY, "legacy-token").unwrap();
        // Back to the eager-pending state: the boot pass already marked the
        // account, and the finding is about the run before that.
        users::open_or_init_cli()
            .unwrap()
            .execute(
                "DELETE FROM global_state WHERE key = ?1 OR key = ?2",
                rusqlite::params![
                    format!("creds_migrated_{other}"),
                    format!("private_tokens_aligned_{other}")
                ],
            )
            .unwrap();

        let deferred_write = |bound: &CredentialStore| {
            users::cli_update_server_profiles_for_user(bound, other, |list| {
                list.push(serde_json::json!({
                    "id": "added", "name": "added", "protocol": "sftp",
                }));
                true
            })
        };
        let rows = || {
            users::open_or_init_cli()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM user_credentials
                     WHERE user_id = ?1 AND credential_id = ?2",
                    rusqlite::params![other, TOKEN_KEY],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        let migrated = || {
            users::open_or_init_cli()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM global_state WHERE key = ?1",
                    rusqlite::params![format!("creds_migrated_{other}")],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };

        // The write holds a handle reopened for another thread; the vault
        // locks and opens again with the same key before that thread runs it.
        let bound = store.reopen();
        CredentialStore::clear_cache();
        CredentialStore::unlock_with_master(MASTER, None).unwrap();
        let refused =
            deferred_write(&bound).expect_err("the write committed after the vault locked");
        assert!(refused.contains("deferred write is refused"), "{refused}");
        assert_eq!(rows(), 0, "the eager pass copied no credential row");
        assert_eq!(migrated(), 0, "the eager pass left the account pending");
        assert_eq!(
            &*store.get_secret(TOKEN_KEY).unwrap(),
            "legacy-token",
            "the eager pass deleted no legacy secret"
        );

        // The same write while its session is still open commits, and still
        // leaves the pass alone: a bound store runs no migration pass at all,
        // so no lock between two of its steps can land mid-pass.
        let live = CredentialStore::from_cache().unwrap().reopen();
        deferred_write(&live).expect("the write commits while its session is open");
        assert_eq!(rows(), 0, "a bound store copied no credential row");
        assert_eq!(migrated(), 0, "a bound store left the account pending");
        assert_eq!(&*store.get_secret(TOKEN_KEY).unwrap(), "legacy-token");

        // A bound store changes no schema either (review on #1712): an older
        // database (a copy put back between the queueing and the write) is
        // refused and stays at its version, and a missing database is refused
        // and stays missing, where an upgrade or a first initialization
        // would have written it after the vault could have locked.
        let path = users::cli_db_path().unwrap();
        let schema = |path: &std::path::Path| {
            rusqlite::Connection::open(path)
                .unwrap()
                .query_row(
                    "SELECT value FROM global_state WHERE key = 'schema_version'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
        };
        let current = schema(&path);
        let set_schema = |version: &str| {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "UPDATE global_state SET value = ?1 WHERE key = 'schema_version'",
                    rusqlite::params![version],
                )
                .unwrap();
        };
        set_schema("4");
        let refused = deferred_write(&live).expect_err("a bound store upgraded an older schema");
        assert!(refused.contains("schema"), "{refused}");
        assert_eq!(schema(&path), "4", "the older database was not upgraded");
        set_schema(&current);
        let aside = path.with_extension("aside");
        std::fs::rename(&path, &aside).unwrap();
        let refused = deferred_write(&live).expect_err("a bound store created the database");
        assert!(refused.contains("without creating it"), "{refused}");
        assert!(!path.exists(), "the missing database stays missing");
        std::fs::rename(&aside, &path).unwrap();

        // Control: the next open of an unbound store runs the eager pass,
        // copies the row and lets the vault go of the legacy secret.
        let unbound = CredentialStore::from_cache().unwrap();
        users::cli_list_users(&unbound).unwrap();
        assert_eq!(rows(), 1, "the eager pass copied the credential row");
        assert_eq!(migrated(), 1, "the eager pass marked the account");
        assert!(
            store.get_secret(TOKEN_KEY).is_err(),
            "the vault let go of the legacy secret"
        );
    }
}
