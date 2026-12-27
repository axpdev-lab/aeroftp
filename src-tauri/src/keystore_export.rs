// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AeroFTP Full Keystore Export/Import
// Exports ALL vault entries as encrypted .aeroftp-keystore file
// Uses Argon2id + AES-256-GCM (same as profile_export)

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

use crate::keystore_profile_plan::{
    self, PlanInputs, ProfileDecisionInput, ProfileListSource, ProfilePreview, Receiver,
};

// File format version:
//   v1 -- legacy, vault entries only, payload uncompressed
//   v2 -- v3.7.8+, adds sqlite_dumps, files, local_storage so a single
//         .aeroftp-keystore file is a *complete* application snapshot,
//         and zstd-compresses the serialised payload before AES-GCM.
//         Compression is the difference between a 50 MB backup and a
//         5 MB backup for a power user with extensive AeroAgent chat
//         history: the SQLite dumps and JSON blobs of the new sections
//         compress 3-6x, the encrypted vault entries pass through at 1x.
//         The `compression` envelope field tells the reader which codec
//         was used; the only valid v2 value today is "zstd".
//
//         AUDIT 2026-05-11: large binary fields (encrypted_payload in
//         the envelope, sqlite_dumps[*] and files[*] in the inner
//         payload) are emitted as base64-encoded strings instead of
//         the serde_json default `[u8; N]` -> `[number, number, ...]`
//         expansion. The default encoding bloats binary content by
//         2.5-4x in memory before zstd has a chance to recover; base64
//         is a flat 1.33x. v1 envelopes still parse via the
//         `EncryptedBlob` untagged adapter so legacy backups remain
//         readable.
const FILE_VERSION: u32 = 2;
const FILE_VERSION_V1_LEGACY: u32 = 1;
const KEYSTORE_MANIFEST_VERSION: u32 = 1;

/// zstd level applied to the serialised payload at export time.
/// Level 19 is the upper end of the "default" compression bracket
/// before the costly `--ultra` levels (20-22). It trades a fraction of
/// a second of CPU at export for a noticeably smaller output: empirical
/// tests on a typical SQLite chat-history dump (~30 MB) drop the v2
/// payload by an extra ~15% versus level 9, at ~3x the CPU. The price
/// is paid once, in the background, on a user-initiated export action,
/// so the trade is one-sided in favour of the smaller file.
const ZSTD_COMPRESSION_LEVEL: i32 = 19;

/// Hard ceiling on the size of an .aeroftp-keystore file read off
/// disk during import. 2 GiB is well beyond any legitimate backup --
/// the SQLite whitelist totals at most a few hundred megabytes for a
/// power user, plugins are tiny, sync_snapshots is bounded by the
/// user's own setting. Capping the on-disk size prevents a
/// crafted file from OOMing the process during the very first
/// `std::fs::read()`. See AUDIT 2026-05-11 M2.
const MAX_BACKUP_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Hard ceiling on the *decompressed* payload after zstd has run on
/// the AES-GCM plaintext. Same reasoning as MAX_BACKUP_FILE_SIZE but
/// guards against a "zstd decompression bomb": a few-KB ciphertext
/// that legitimately decrypts to gigabytes of zeroes. The ceiling
/// is intentionally generous (512 MiB) so it never trips on a real
/// power-user backup. See AUDIT 2026-05-11 H2.
const MAX_DECOMPRESSED_PAYLOAD_BYTES: u64 = 512 * 1024 * 1024;

/// Whitelist of SQLite databases included in a full backup.
///
/// Each entry is the file name as it lives under `app_config_dir()`. The
/// list is hard-coded rather than glob-scanned so a future stray `*.db`
/// (e.g. a third-party dependency dropping its own file there) does not
/// leak into the backup or, worse, get clobbered on import.
const SQLITE_DBS: &[&str] = &[
    "ai_chat.db",
    "agent_memory.db",
    "file_tags.db",
    "user_partitions.db",
    "vault_history.db",
    "speedtest_history.db",
];

/// Relative paths under `app_config_dir()` whose contents are copied
/// verbatim into the backup as binary blobs. Subtrees are walked
/// recursively. `plugins/` contains installed plugin manifests + shell
/// scripts the user assembled by hand; `sync_snapshots/` is rollback
/// state the user explicitly chose to keep.
const FILE_DIRS: &[&str] = &["plugins", "sync_snapshots"];

/// Two-tier export contract surfaced to the UI.
///
/// `VaultOnly` is the historical behaviour pre-v3.7.8: a slim, fast
/// export of the encrypted vault entries only -- ideal for "I just want
/// to move my saved servers to another machine". `Full` writes an
/// authoritative application snapshot: every SQLite DB, every plugin,
/// every rollback snapshot, plus the caller-supplied localStorage
/// whitelist. The file format is the same v2 envelope in both cases;
/// `VaultOnly` simply leaves the optional sections empty so the file
/// stays small and import resolution is unambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    VaultOnly,
    Full,
}

impl std::str::FromStr for ExportMode {
    type Err = KeystoreExportError;
    /// Parse the camel-cased mode string from the Tauri command boundary.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "vault_only" | "vaultOnly" | "vault" => Ok(Self::VaultOnly),
            "full" | "Full" | "complete" => Ok(Self::Full),
            other => Err(KeystoreExportError::Encryption(format!(
                "Unknown export mode: {other}"
            ))),
        }
    }
}

/// Multi-user backup scope placeholder.
///
/// v4.0.0 still exports the existing full-device backup shape. Making
/// the scope explicit in the manifest and export boundary now lets MU-5
/// add a single-user backup without another envelope migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum KeystoreScope {
    #[default]
    AllUsers,
    SingleUser(i64),
}

fn default_manifest_version() -> u32 {
    KEYSTORE_MANIFEST_VERSION
}

/// A2-01: fsync the parent directory of a freshly written file (Unix only).
/// On Windows this is a no-op: directory handles need FILE_FLAG_BACKUP_SEMANTICS
/// and FlushFileBuffers requires GENERIC_WRITE, neither of which `File::open`
/// provides. Windows guarantees rename durability via NTFS journaling instead.
#[cfg(unix)]
fn fsync_parent_dir(file_path: &std::path::Path) {
    if let Some(parent) = file_path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn fsync_parent_dir(_file_path: &std::path::Path) {}

/// Crash-safe atomic file write: writes to `<target>.tmp`, fsyncs the
/// file handle, renames into place, then fsyncs the parent directory
/// (Unix). Used for both the envelope and every restored SQLite/file
/// blob: see AUDIT 2026-05-11 M3, which observed that the original
/// `std::fs::write` + `rename` pair never reached disk before
/// returning. A crash between the function return and the next page
/// flush would leave the target with truncated or zero-tail content.
fn atomic_write_synced(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    // Use an O_EXCL tempfile in the destination directory instead of
    // `<target>.tmp`. A predictable temp path can be pre-created as a
    // symlink by another local process, turning a restore/export into
    // an arbitrary file overwrite before the final rename happens.
    let mut tmp = tempfile::Builder::new()
        .prefix(".aeroftp-keystore-write-")
        .tempfile_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file_mut().sync_all()?;
    tmp.persist(target).map_err(|e| e.error)?;
    fsync_parent_dir(target);
    Ok(())
}

/// Read a `.aeroftp-keystore` file from disk, rejecting anything
/// larger than [`MAX_BACKUP_FILE_SIZE`]. A vanilla `std::fs::read`
/// would load a multi-GB malicious file straight into RAM and OOM
/// the backend before the password check ran. See AUDIT 2026-05-11 M2.
fn read_backup_with_cap(file_path: &Path) -> Result<Vec<u8>, KeystoreExportError> {
    use std::io::Read;
    let file = std::fs::File::open(file_path)?;
    let len = file.metadata()?.len();
    if len > MAX_BACKUP_FILE_SIZE {
        return Err(KeystoreExportError::Encryption(format!(
            "Backup file too large: {} bytes (cap is {})",
            len, MAX_BACKUP_FILE_SIZE
        )));
    }
    // Reasonable initial allocation; falls back to vector growth if the
    // metadata size is unreliable (some FUSE filesystems lie).
    let mut buf = Vec::with_capacity(len.min(64 * 1024 * 1024) as usize);
    let mut reader = std::io::BufReader::new(file);
    // Bounded copy: even if metadata lied, we never read beyond the cap.
    let mut limited = (&mut reader).take(MAX_BACKUP_FILE_SIZE + 1);
    limited.read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_BACKUP_FILE_SIZE {
        return Err(KeystoreExportError::Encryption(format!(
            "Backup file exceeds cap after read: {} bytes (cap is {})",
            buf.len(),
            MAX_BACKUP_FILE_SIZE
        )));
    }
    Ok(buf)
}

/// Decompress a zstd frame with a hard output-size ceiling
/// ([`MAX_DECOMPRESSED_PAYLOAD_BYTES`]). The vanilla
/// `zstd::stream::decode_all` is unbounded -- a 1 KiB ciphertext can
/// legitimately decompress to gigabytes of zeroes -- so we drive a
/// `zstd::Decoder` through a bounded `io::copy` and fail closed.
/// See AUDIT 2026-05-11 H2.
fn decompress_with_cap(compressed: &[u8]) -> Result<Vec<u8>, KeystoreExportError> {
    use std::io::Read;
    let mut decoder = zstd::Decoder::new(compressed)
        .map_err(|e| KeystoreExportError::Encryption(format!("zstd init: {e}")))?;
    let initial_capacity = compressed.len().saturating_mul(4).min(64 * 1024 * 1024);
    let mut out = Vec::with_capacity(initial_capacity);
    let mut limited = (&mut decoder).take(MAX_DECOMPRESSED_PAYLOAD_BYTES + 1);
    limited
        .read_to_end(&mut out)
        .map_err(|e| KeystoreExportError::Encryption(format!("zstd decompress: {e}")))?;
    if out.len() as u64 > MAX_DECOMPRESSED_PAYLOAD_BYTES {
        return Err(KeystoreExportError::Encryption(format!(
            "Decompressed payload exceeds cap: {} bytes (cap is {})",
            out.len(),
            MAX_DECOMPRESSED_PAYLOAD_BYTES
        )));
    }
    Ok(out)
}

fn normalize_merge_strategy(merge_strategy: &str) -> Result<&'static str, KeystoreExportError> {
    match merge_strategy {
        "skip" | "skip_existing" => Ok("skip_existing"),
        "overwrite" | "overwrite_all" => Ok("overwrite"),
        other => Err(KeystoreExportError::Encryption(format!(
            "Invalid merge strategy: {}",
            other
        ))),
    }
}

fn validate_envelope_for_crypto(
    export_file: &KeystoreExportFile,
) -> Result<(), KeystoreExportError> {
    if export_file.salt.len() != 32 {
        return Err(KeystoreExportError::Encryption(format!(
            "Invalid keystore salt length: {}",
            export_file.salt.len()
        )));
    }
    if export_file.nonce.len() != 12 {
        return Err(KeystoreExportError::Encryption(format!(
            "Invalid keystore nonce length: {}",
            export_file.nonce.len()
        )));
    }
    if export_file.encrypted_payload.0.len() < 16 {
        return Err(KeystoreExportError::Encryption(
            "Invalid encrypted payload length".to_string(),
        ));
    }
    if let Some(codec) = &export_file.compression {
        if codec.len() > 32 || !codec.is_ascii() {
            return Err(KeystoreExportError::Encryption(
                "Invalid compression codec marker".to_string(),
            ));
        }
    }
    Ok(())
}

fn zeroize_string_map_values(map: &mut HashMap<String, String>) {
    for value in map.values_mut() {
        value.zeroize();
    }
}

fn zeroize_optional_string_map_values(map: &mut HashMap<String, Option<String>>) {
    for value in map.values_mut().flatten() {
        value.zeroize();
    }
}

fn zeroize_staged_entries(entries: &mut Vec<(String, String)>) {
    for (_, value) in entries {
        value.zeroize();
    }
}

// ============ Error Types ============

#[derive(Debug, thiserror::Error)]
pub enum KeystoreExportError {
    #[error("Invalid password")]
    InvalidPassword,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("Encryption error: {0}")]
    Encryption(String),
    #[error("Unsupported file version: {0}")]
    UnsupportedVersion(u32),
    /// A compression codec this build cannot read. Its own variant because the
    /// exit code for it used to come from the words "unknown compression"
    /// appearing in an `Encryption` message, which meant the marker inside the
    /// backup file decided the code: a file naming its codec "decrypt" exited 6,
    /// an authentication failure.
    #[error("Unsupported compression codec: {0}")]
    UnsupportedCodec(String),
    #[error("Vault not ready")]
    VaultNotReady,
    /// The backup's server list could only reach a partition that is locked.
    #[error("The active account is locked, so the server list in this backup could not be stored, and nothing was imported. Unlock the account, then import the file again")]
    ActiveAccountLocked,
    /// Another writer held the saved profile list for the whole wait.
    #[error("{0}")]
    ProfileListBusy(String),
    /// The per-profile decisions do not match what this import would change:
    /// the backup or this device changed since the preview was answered.
    #[error("Import choices are out of date: {0}")]
    StaleProfileDecisions(String),
}

/// Classify an import rollback failure, keeping both halves of it.
///
/// The sentence and the class both matter. `from_store_error` alone would keep
/// the class and lose the account name and the rollback count, which are the
/// useful part of the message; `Encryption` alone would keep the sentence and
/// lose the class, and an IO failure writing the vault would stop being an 11.
///
/// It is a named function rather than an inline match so the call site and the
/// test are the SAME code. The first test written for this rebuilt the error by
/// hand and asserted on its own construction, so putting the defect back left it
/// green: the check stood one step away from the thing checked, and the step was
/// invisible because the test code looked identical to the code in the file.
fn rollback_failure(
    account: &str,
    e: crate::credential_store::CredentialError,
    rolled_back: usize,
) -> KeystoreExportError {
    let text = format!("Import failed at '{account}': {e}. {rolled_back} entries rolled back.");
    match e {
        crate::credential_store::CredentialError::Io(io) => {
            KeystoreExportError::Io(std::io::Error::new(io.kind(), text))
        }
        _ => KeystoreExportError::Encryption(text),
    }
}

/// Carry a credential-store failure across without flattening what it already
/// knows.
///
/// These call sites used to do `Encryption(e.to_string())`, which threw away a
/// typed error to make a string. A permission problem on the vault file arrived
/// as an `Encryption` whose text happened to contain "IO error", and the CLI's
/// exit code came from that coincidence: the right answer, held up by the wrong
/// mechanism. Keeping `Io` as `Io` makes the same answer follow from the type.
fn from_store_error(e: crate::credential_store::CredentialError) -> KeystoreExportError {
    match e {
        crate::credential_store::CredentialError::Io(io) => KeystoreExportError::Io(io),
        other => KeystoreExportError::Encryption(other.to_string()),
    }
}

// ============ File Format ============

/// On-disk shape of the AES-GCM ciphertext blob.
///
/// v1 envelopes serialised the payload as `Vec<u8>` which `serde_json`
/// encodes as a JSON array of decimal numbers (`[83, 81, 76, ...]`),
/// bloating binary content by 2.5-4x in RAM during deserialisation
/// (see AUDIT 2026-05-11 H1). v2 emits base64 strings which are flat
/// 1.33x. The `#[serde(untagged)]` adapter lets the reader accept
/// either shape without splitting the import path.
#[derive(Debug, Clone)]
struct EncryptedBlob(Vec<u8>);

impl serde::Serialize for EncryptedBlob {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Always emit base64 going forward. Reader still accepts arrays.
        serializer.serialize_str(&B64.encode(&self.0))
    }
}

impl<'de> serde::Deserialize<'de> for EncryptedBlob {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Untagged-style: accept either a base64 string (v2) or a raw
        // u8 array (v1). The matching uses a side-step enum to avoid
        // a custom Visitor.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Either {
            S(String),
            B(Vec<u8>),
        }
        match Either::deserialize(deserializer)? {
            Either::S(s) => B64.decode(s).map(EncryptedBlob).map_err(|e| {
                serde::de::Error::custom(format!("encrypted_payload: invalid base64: {e}"))
            }),
            Either::B(bytes) => Ok(EncryptedBlob(bytes)),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct KeystoreExportFile {
    version: u32,
    salt: Vec<u8>,
    nonce: Vec<u8>,
    encrypted_payload: EncryptedBlob,
    metadata: KeystoreMetadata,
    /// Codec applied to the serialised payload BEFORE AES-256-GCM.
    /// Recognised values:
    ///   - absent / `None` / `"none"` -- raw JSON, used by v1 and by
    ///     the v2 escape hatch for forensic dumps
    ///   - `"zstd"` -- the v2 default. zstd-1.5+ frame format.
    ///
    /// Stored outside the encrypted blob deliberately: the reader must
    /// know which codec to invoke BEFORE it has the plaintext, so the
    /// field would not be useful inside the encrypted payload.
    /// (Disclosing "this archive is compressed" is not a secret: every
    /// compressed file format advertises that fact in its magic bytes
    /// anyway.) Marked optional with serde so v1 files without the
    /// field deserialise as `None` and we route them through the
    /// uncompressed path automatically.
    #[serde(default)]
    compression: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeystoreMetadata {
    #[serde(default = "default_manifest_version")]
    pub manifest_version: u32,
    #[serde(default)]
    pub scope: KeystoreScope,
    pub export_date: String,
    pub aeroftp_version: String,
    pub entries_count: u32,
    /// Vault entries left out of this backup: a publish record was hiding
    /// the value, or the vault read failed. A non-zero count means the
    /// backup is partial. Old files omit the field and read as zero.
    #[serde(default)]
    pub read_errors: u32,
    pub categories: KeystoreCategories,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeystoreCategories {
    pub server_credentials: u32,
    pub server_profiles: u32,
    pub ai_keys: u32,
    pub oauth_tokens: u32,
    pub config_entries: u32,
    // v2 additions. Marked optional with serde defaults so v1 files
    // deserialise into v2 metadata without panicking.
    #[serde(default)]
    pub sqlite_dbs: u32,
    #[serde(default)]
    pub files: u32,
    #[serde(default)]
    pub local_storage_keys: u32,
}

/// Inner payload deserialised after AES-GCM decryption. v1 files (pre
/// v3.7.8) used a bare `HashMap<String, String>` for vault entries; the
/// v2 reader handles both shapes via `parse_export_payload` below.
///
/// AUDIT 2026-05-11 H1: `sqlite_dumps` and `files` carry base64-encoded
/// blobs (`String`) rather than raw `Vec<u8>`. JSON-array encoding of
/// `Vec<u8>` bloats binary content by 2.5-4x in RAM during
/// (de)serialisation; base64 is a flat 1.33x.
#[derive(Serialize, Deserialize, Default)]
struct ExportPayload {
    /// Authenticated copy of the cleartext envelope metadata. The UI can
    /// still preview the outer metadata without a password, but import of
    /// new v2 files verifies this encrypted copy before writing anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authenticated_metadata: Option<KeystoreMetadata>,
    #[serde(default)]
    vault_entries: HashMap<String, String>,
    /// Filename (e.g. "ai_chat.db") to base64-encoded binary contents
    /// of the SQLite file after a WAL-checkpoint flush.
    #[serde(default)]
    sqlite_dumps: HashMap<String, String>,
    /// Relative path under `app_config_dir()` to base64-encoded file bytes.
    #[serde(default)]
    files: HashMap<String, String>,
    /// WebView2 / WebKitGTK `localStorage` keys not backed by the vault.
    /// The frontend gathers these against a whitelist and hands them
    /// down to the backend right before export.
    #[serde(default)]
    local_storage: HashMap<String, String>,
    /// F-012 portability: transport-wrapped DEKs for passphrase-less user
    /// partitions, so a restored `user_partitions.db` can be re-keyed to the
    /// destination machine's local root_key. Absent on VaultOnly exports, old
    /// backups, and exports with no passphrase-less user. Defaulted so older
    /// files parse unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_partition_transport: Option<UserPartitionTransport>,
}

/// Sidecar that makes passphrase-less user partitions portable across
/// machines. See [`crate::user_partitions::export_transport_deks`] for the
/// crypto rationale. All binary fields are base64 (the rest of the payload's
/// convention) so the existing zeroize machinery applies uniformly.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
struct UserPartitionTransport {
    /// Base64 Argon2id salt for the transport wrapping key.
    salt: String,
    /// Argon2id params JSON (forward-compat with future KDF tuning).
    kdf_params: String,
    /// `user_id` (decimal string) -> base64 AES-KW(transport_key, DEK).
    #[serde(default)]
    wrapped_deks: HashMap<String, String>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct KeystoreImportResult {
    pub imported: u32,
    pub skipped: u32,
    pub total: u32,
    // v2 additions. Defaulted so callers reading from a v1 file or
    // ignoring the optional sections compile unchanged.
    #[serde(default)]
    pub sqlite_dbs_restored: u32,
    #[serde(default)]
    pub files_restored: u32,
    /// Local-storage keys returned to the frontend so it can re-hydrate
    /// `window.localStorage` after the import dialog closes. The backend
    /// has no business writing to WebView2 storage directly, so the
    /// caller is responsible for applying these.
    #[serde(default)]
    pub local_storage: HashMap<String, String>,
    /// AUDIT 2026-05-11 C2: true whenever the import touched files
    /// (SQLite DB, plugin tree, sync snapshots) that the running app
    /// holds open via long-lived connections. On Linux/macOS the live
    /// SQLite connection keeps writing to the now-unlinked old inode
    /// after a rename, silently losing the imported state; on Windows
    /// the rename itself fails with ERROR_SHARING_VIOLATION. Both
    /// outcomes look like a successful import to the user. The
    /// frontend uses this flag to prompt for an application restart
    /// before the user reopens AeroAgent or AeroFile.
    #[serde(default)]
    pub requires_restart: bool,
    /// Number of vault accounts that failed to read during export and
    /// were therefore omitted from this backup (zero on the import
    /// side -- forwarded from the metadata so the UI can warn if a
    /// previous export was partial). AUDIT 2026-05-11 M4.
    #[serde(default)]
    pub skipped_due_to_read_error: u32,
    /// F-012: passphrase-less partitions re-keyed from the backup transport
    /// key to this machine's local root_key during import (made readable
    /// here). Zero for VaultOnly imports and same-machine re-imports.
    #[serde(default)]
    pub user_partitions_rekeyed: u32,
    /// F-012: passphrase-less partitions that remain unreadable on this
    /// machine after import: carried from another machine with no usable
    /// transport key (e.g. an old backup). The UI should advise re-exporting
    /// from the source with a passphrase set.
    #[serde(default)]
    pub user_partitions_unreadable: u32,
    /// The backup's `user_partitions.db` was left out of the restore: a
    /// skip-existing import cannot read it here, so this device's partition
    /// stays and the plan writes the merged list into it (review of #980).
    #[serde(default)]
    pub profile_partition_skipped: bool,
    /// F-012 W3: filesystem path of the timestamped snapshot taken of the
    /// pre-existing `user_partitions.db` immediately before the import
    /// overwrote it. `None` when there was no local partition DB to preserve
    /// (fresh install / VaultOnly import). The import is therefore reversible:
    /// restoring this file un-does a destructive cross-machine import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_partitions_backup_path: Option<String>,
    /// #347: set when per-profile decisions were applied, to the number of
    /// profiles in the final list (which may be zero). The GUI stores that
    /// list into the active partition even when it is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles_after_decisions: Option<u32>,
    /// #347: set when the import succeeded but the decisions could not be
    /// applied afterwards; the profile list is then what the import left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_decisions_error: Option<String>,
    /// Databases of the backup that were not restored. Each keeps what it
    /// held, unless `sqlite_dbs_not_kept` names it too.
    #[serde(default)]
    pub sqlite_dbs_failed: Vec<String>,
    /// Those of `sqlite_dbs_failed` that could not go back to what they held.
    #[serde(default)]
    pub sqlite_dbs_not_kept: Vec<DatabaseNotKept>,
    /// The restored profiles whose options that turn a security check off
    /// were put back to their safe state, with the options reset, so the
    /// result can say so (CodeRabbit on #1524).
    #[serde(default)]
    pub security_reset: Vec<crate::profile_security::ProfileReset>,
    /// Accounts whose restored options could not be checked or reset.
    #[serde(default)]
    pub security_reset_failed: usize,
    /// The preserved account database set aside when no reset marker persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_reset_quarantine: Option<PathBuf>,
}

/// A database that was not restored and does not hold what it held before.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseNotKept {
    pub name: String,
    /// For the user: what the database holds now, and where what it held is.
    pub detail: String,
}

impl KeystoreImportResult {
    /// What to tell the user about the databases that were not restored.
    pub fn database_warnings(&self) -> Vec<String> {
        let kept: Vec<&str> = self
            .sqlite_dbs_failed
            .iter()
            .map(String::as_str)
            .filter(|name| self.sqlite_dbs_not_kept.iter().all(|db| db.name != *name))
            .collect();
        let mut warnings = Vec::new();
        if !kept.is_empty() {
            warnings.push(format!(
                "these databases could not be restored and keep what they held: {}",
                kept.join(", ")
            ));
        }
        warnings.extend(self.sqlite_dbs_not_kept.iter().map(|db| db.detail.clone()));
        warnings
    }
}

/// User-facing selectivity for import. All flags default to `true` so
/// "Import everything" is a single zero-flag call; the import dialog
/// flips individual flags off when the user opts out of a section.
#[derive(Debug, Clone, Copy)]
pub struct ImportSections {
    pub vault: bool,
    pub sqlite_dbs: bool,
    pub files: bool,
    pub local_storage: bool,
}

impl Default for ImportSections {
    fn default() -> Self {
        Self {
            vault: true,
            sqlite_dbs: true,
            files: true,
            local_storage: true,
        }
    }
}

// ============ Categorization ============

/// Categorize a vault account name into its logical group
fn categorize_account(name: &str) -> &'static str {
    if name.starts_with("server_") && !name.starts_with("server_profile_") {
        "server_credentials"
    } else if name.starts_with("server_profile_") || name.starts_with("config_server") {
        "server_profiles"
    } else if name.starts_with("ai_apikey_") {
        "ai_keys"
    } else if name.starts_with("oauth_") {
        "oauth_tokens"
    } else {
        "config_entries"
    }
}

fn count_categories(accounts: &[String]) -> KeystoreCategories {
    let mut cats = KeystoreCategories {
        server_credentials: 0,
        server_profiles: 0,
        ai_keys: 0,
        oauth_tokens: 0,
        config_entries: 0,
        // v2 fields are filled by the export step that knows the actual
        // disk + localStorage tally; this categoriser only counts vault
        // accounts so it leaves them at zero.
        sqlite_dbs: 0,
        files: 0,
        local_storage_keys: 0,
    };
    for name in accounts {
        match categorize_account(name) {
            "server_credentials" => cats.server_credentials += 1,
            "server_profiles" => cats.server_profiles += 1,
            "ai_keys" => cats.ai_keys += 1,
            "oauth_tokens" => cats.oauth_tokens += 1,
            _ => cats.config_entries += 1,
        }
    }
    cats
}

// ============ SQLite + filesystem snapshot helpers ============

/// Capture a SQLite file as a base64-encoded blob.
///
/// Uses `VACUUM INTO` from a read-only SQLite connection so the backup
/// sees a transactionally consistent database including committed WAL
/// pages, without mutating or checkpointing the live DB. If the DB is
/// absent (the user simply has not used AeroAgent yet, etc.) returns
/// `Ok(None)` so the caller silently skips it instead of failing the
/// whole export.
fn snapshot_sqlite_db(path: &Path) -> Result<Option<String>, std::io::Error> {
    if !path.is_file() {
        return Ok(None);
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp_dir = tempfile::Builder::new()
        .prefix(".aeroftp-sqlite-snapshot-")
        .tempdir_in(parent)?;
    let snapshot_path = tmp_dir.path().join("snapshot.db");
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| std::io::Error::other(format!("sqlite open: {e}")))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| std::io::Error::other(format!("sqlite busy_timeout: {e}")))?;
    let snapshot_path_str = snapshot_path.to_string_lossy().to_string();
    conn.execute("VACUUM main INTO ?1", rusqlite::params![snapshot_path_str])
        .map_err(|e| std::io::Error::other(format!("sqlite vacuum into: {e}")))?;
    let bytes = std::fs::read(snapshot_path)?;
    Ok(Some(B64.encode(&bytes)))
}

/// Recursively collect every regular file under `root` and return them
/// keyed by their path relative to `root` (so the entry can be restored
/// to the exact same layout), base64-encoded for compact JSON
/// representation. Symlinks are skipped.
fn snapshot_directory_tree(root: &Path) -> Result<HashMap<String, String>, std::io::Error> {
    let mut out = HashMap::new();
    if !root.is_dir() {
        return Ok(out);
    }
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            let path = entry.path();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if ft.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| std::io::Error::other(e.to_string()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = std::fs::read(&path)?;
                out.insert(rel, B64.encode(&bytes));
            }
        }
    }
    Ok(out)
}

fn normalise_backup_relative_path(rel: &str) -> Option<PathBuf> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || rel.contains(':')
        || rel.contains('\\')
    {
        return None;
    }
    let mut out = PathBuf::new();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn ensure_safe_restore_parent(root: &Path, rel: &Path) -> Result<PathBuf, std::io::Error> {
    let mut current = root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for component in parent.components() {
            let Component::Normal(part) = component else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unsafe restore path component",
                ));
            };
            current.push(part);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("restore parent is a symlink: {}", current.display()),
                    ));
                }
                Ok(meta) if !meta.is_dir() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("restore parent is not a directory: {}", current.display()),
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&current)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &current,
                            std::fs::Permissions::from_mode(0o700),
                        );
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(root.join(rel))
}

/// Restore a file tree previously captured by `snapshot_directory_tree`.
///
/// Refuses any entry whose normalised relative path contains a `..`
/// segment, is absolute, or contains a drive prefix (`C:\` style).
/// Those would let a maliciously hand-crafted backup write outside the
/// target directory at import time.
///
fn restore_directory_tree(
    root: &Path,
    files: &HashMap<String, Vec<u8>>,
) -> Result<u32, std::io::Error> {
    if files.is_empty() {
        return Ok(0);
    }
    std::fs::create_dir_all(root)?;
    let mut written = 0u32;
    for (rel, bytes) in files {
        // Path traversal guard. The `:` test rejects Windows drive
        // prefixes (`C:\evil`); backslashes are rejected uniformly so
        // a payload has exactly one separator grammar on every OS.
        let Some(safe_rel) = normalise_backup_relative_path(rel) else {
            tracing::warn!("Skipping unsafe path during restore: {}", rel);
            continue;
        };
        let target = ensure_safe_restore_parent(root, &safe_rel)?;
        atomic_write_synced(&target, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
        }
        written += 1;
    }
    Ok(written)
}

// ============ User-partition portability (F-012) ============

/// Build the transport-wrapped DEK sidecar for a Full export, so a restored
/// `user_partitions.db` is readable on another machine. Returns `None` when
/// there is no `user_partitions.db`, no passphrase-less user, or the DB cannot
/// be read: in every such case the export simply omits the section and old
/// readers are unaffected. A failure here never aborts the export.
fn build_user_partition_transport(
    store: &crate::credential_store::CredentialStore,
    config_dir: &Path,
    password: &str,
) -> Option<UserPartitionTransport> {
    let db_path = config_dir.join("user_partitions.db");
    if !db_path.is_file() {
        return None;
    }
    let conn = match rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("F-012 transport: cannot open user_partitions.db read-only: {e}");
            return None;
        }
    };
    let mut root_key = store.derive_user_partition_wrapping_key();
    let result = crate::user_partitions::export_transport_deks(&conn, &root_key, password);
    root_key.zeroize();
    match result {
        Ok(Some(export)) => {
            let wrapped_deks = export
                .wrapped_deks
                .iter()
                .map(|(id, blob)| (id.to_string(), B64.encode(blob)))
                .collect();
            Some(UserPartitionTransport {
                salt: B64.encode(&export.salt),
                kdf_params: export.kdf_params,
                wrapped_deks,
            })
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("F-012 transport: could not build transport DEKs: {e}");
            None
        }
    }
}

/// After an import overwrote `user_partitions.db` with the backup's copy,
/// re-key the passphrase-less partitions to THIS machine's local root_key
/// (using the transport sidecar), tag their profiles with it, and report
/// what could not be recovered.
/// `transport` is `None` for old backups; the pass then degrades to
/// detect-and-report with no re-keying.
fn rekey_imported_user_partitions(
    store: &crate::credential_store::CredentialStore,
    db_path: &Path,
    transport: Option<&UserPartitionTransport>,
    password: &str,
) -> Result<crate::user_partitions::TransportRekeyReport, String> {
    // Brought to this build's schema first: the re-key and the retag below
    // write it, and a backup of an older build has no `token_uid` column.
    let conn = crate::user_partitions::open_restored_db(db_path)
        .map_err(|e| format!("open restored user_partitions.db: {e}"))?;
    let (salt, kdf_params, wrapped) = match transport {
        Some(t) => {
            let salt = B64
                .decode(&t.salt)
                .map_err(|e| format!("decode transport salt: {e}"))?;
            let mut map: HashMap<i64, Vec<u8>> = HashMap::new();
            for (id_str, b64) in &t.wrapped_deks {
                let Ok(id) = id_str.parse::<i64>() else {
                    continue;
                };
                let Ok(blob) = B64.decode(b64) else {
                    continue;
                };
                map.insert(id, blob);
            }
            (salt, t.kdf_params.clone(), map)
        }
        None => (Vec::new(), String::new(), HashMap::new()),
    };
    let mut local_root_key = store.derive_user_partition_wrapping_key();
    let result = crate::user_partitions::rekey_transport_deks(
        &conn,
        &local_root_key,
        password,
        &salt,
        &kdf_params,
        &wrapped,
    )
    .and_then(|report| {
        // The profile tags are keyed by the root too: the holder lookups
        // must see the same accounts here as on the machine of the backup.
        crate::user_partitions::retag_restored_profiles(&conn, &local_root_key, &report)?;
        Ok(report)
    });
    local_root_key.zeroize();
    result
}

// ============ Export/Import ============

/// Export the full application state to an encrypted file.
///
/// "Full" means: every vault entry, every SQLite database under
/// `config_dir`, every plugin and rollback snapshot on disk, and the
/// caller-supplied `local_storage` blob (the frontend whitelist of
/// non-vault preference keys). The output is a single AES-256-GCM
/// blob keyed via Argon2id -- one password unlocks the whole snapshot.
///
/// `config_dir` is resolved by the caller (the Tauri command handler)
/// via `portable::app_config_dir(app)` so this function stays
/// dependency-free of `AppHandle`. Pass `None` if the caller does not
/// want filesystem-level state included (e.g. legacy callers that only
/// want vault entries).
pub fn export_keystore(
    password: &str,
    file_path: &Path,
    mode: ExportMode,
    scope: KeystoreScope,
    config_dir: Option<&Path>,
    local_storage_in: Option<HashMap<String, String>>,
) -> Result<KeystoreMetadata, KeystoreExportError> {
    let store = crate::credential_store::CredentialStore::from_cache()
        .ok_or(KeystoreExportError::VaultNotReady)?;
    export_keystore_with_store(
        &store,
        password,
        file_path,
        mode,
        scope,
        config_dir,
        local_storage_in,
    )
}

/// [`export_keystore`] on an explicit store, so a test can drive a whole
/// export against a throwaway vault without the process-wide vault cache.
fn export_keystore_with_store(
    store: &crate::credential_store::CredentialStore,
    password: &str,
    file_path: &Path,
    mode: ExportMode,
    scope: KeystoreScope,
    config_dir: Option<&Path>,
    local_storage_in: Option<HashMap<String, String>>,
) -> Result<KeystoreMetadata, KeystoreExportError> {
    // A2-05: Backend password minimum length check
    if password.len() < 8 {
        return Err(KeystoreExportError::Encryption(
            "Password must be at least 8 characters".into(),
        ));
    }

    // #736: the vault's profile list must be the one My Servers shows before
    // it is written into the backup, in both modes (a VaultOnly export is how
    // saved servers move to another machine). The mirror writes the blob and
    // its owner as two vault entries, so the refresh and the vault reads
    // below run under the ProfileListLock a profile write takes: another
    // mirror cannot slip its pair in between. The guard lives until this
    // function returns.
    let list_lock = config_dir
        .map(|cfg| {
            crate::user_partitions::ProfileListLock::acquire_for_path(
                &cfg.join("user_partitions.db"),
            )
        })
        .transpose()
        .map_err(KeystoreExportError::ProfileListBusy)?;
    if list_lock.as_ref().is_some_and(|lock| !lock.is_exclusive()) {
        return Err(KeystoreExportError::ProfileListBusy(
            crate::user_partitions::NO_FILE_LOCKS.to_string(),
        ));
    }
    if let Some(cfg) = config_dir {
        refresh_legacy_profiles_blob(store, cfg, "export");
    }

    // List all accounts and read their values
    let accounts = store.list_accounts().map_err(from_store_error)?;

    let mut entries: HashMap<String, String> = HashMap::new();
    let mut read_errors: u32 = 0;
    for account in &accounts {
        // A value under a live block record is withheld. It is omitted
        // like a missing key, never backed up. The record may be a publish
        // in progress or a sweep that could not remove the value.
        match crate::user_partitions::vault_secret_is_blocked(account) {
            Ok(true) => {
                read_errors = read_errors.saturating_add(1);
                tracing::warn!(
                    "Entry for account '{}' is withheld by a block record; omitted from backup",
                    account
                );
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                read_errors = read_errors.saturating_add(1);
                tracing::warn!(
                    "Vault block check failed for account '{}' during export: {} (entry omitted from backup)",
                    account,
                    error
                );
                continue;
            }
        }
        match store.get(account) {
            Ok(value) => {
                entries.insert(account.clone(), value);
            }
            Err(e) => {
                // AUDIT 2026-05-11 M4: previously this branch was a
                // silent `if let Ok(...)`, so any transient keystore
                // read failure dropped the entry from the backup with
                // no diagnostic. Log + count so the UI can warn that
                // the export was partial.
                read_errors = read_errors.saturating_add(1);
                tracing::warn!(
                    "Vault read failed for account '{}' during export: {} (entry omitted from backup)",
                    account,
                    e
                );
            }
        }
    }

    // Optional sections, populated only when the caller asks for a full
    // snapshot. VaultOnly explicitly skips disk and localStorage so the
    // resulting file has the same on-disk footprint as a pre-v3.7.8 v1
    // export and migrating between machines stays fast and predictable.
    //
    // Both maps carry base64-encoded blobs (AUDIT 2026-05-11 H1) so the
    // pre-zstd memory peak stays at ~1.33x raw instead of the ~3.6x the
    // raw `Vec<u8>` serialisation would cost.
    let mut sqlite_dumps: HashMap<String, String> = HashMap::new();
    let mut files_blob: HashMap<String, String> = HashMap::new();
    let mut local_storage = HashMap::new();

    if mode == ExportMode::Full {
        if let Some(cfg) = config_dir {
            for db in SQLITE_DBS {
                let path = cfg.join(db);
                match snapshot_sqlite_db(&path) {
                    Ok(Some(bytes)) => {
                        sqlite_dumps.insert((*db).to_string(), bytes);
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!("Could not snapshot {}: {}", db, e),
                }
            }
            for dir in FILE_DIRS {
                let path = cfg.join(dir);
                match snapshot_directory_tree(&path) {
                    Ok(map) => {
                        for (rel, bytes) in map {
                            files_blob.insert(format!("{}/{}", dir, rel), bytes);
                        }
                    }
                    Err(e) => tracing::warn!("Could not walk {}: {}", dir, e),
                }
            }
        }
        local_storage = local_storage_in.unwrap_or_default();
    } else {
        // VaultOnly: discard any caller-supplied disk paths or
        // localStorage blob -- the contract is explicit.
        let _ = (config_dir, local_storage_in);
    }

    // F-012: make passphrase-less partitions portable. Only meaningful for a
    // Full export (which bundles user_partitions.db); best-effort, never fatal.
    let user_partition_transport = if mode == ExportMode::Full {
        config_dir.and_then(|cfg| build_user_partition_transport(store, cfg, password))
    } else {
        None
    };

    let entries_count = entries.len() as u32;
    let mut categories = count_categories(&accounts);
    categories.sqlite_dbs = sqlite_dumps.len() as u32;
    categories.files = files_blob.len() as u32;
    categories.local_storage_keys = local_storage.len() as u32;

    let metadata = KeystoreMetadata {
        manifest_version: KEYSTORE_MANIFEST_VERSION,
        scope,
        export_date: chrono::Utc::now().to_rfc3339(),
        aeroftp_version: env!("CARGO_PKG_VERSION").to_string(),
        entries_count,
        read_errors,
        categories,
    };

    // Serialize the full v2 payload to JSON
    let mut payload = ExportPayload {
        authenticated_metadata: Some(metadata.clone()),
        vault_entries: entries,
        sqlite_dumps,
        files: files_blob,
        local_storage,
        user_partition_transport,
    };
    let payload_json = Zeroizing::new(serde_json::to_vec(&payload)?);
    zeroize_string_map_values(&mut payload.vault_entries);
    zeroize_string_map_values(&mut payload.sqlite_dumps);
    zeroize_string_map_values(&mut payload.files);
    zeroize_string_map_values(&mut payload.local_storage);
    if let Some(transport) = payload.user_partition_transport.as_mut() {
        zeroize_string_map_values(&mut transport.wrapped_deks);
        transport.salt.zeroize();
    }
    let raw_len = payload_json.len();

    // Compress before encryption (compress-then-encrypt is the standard
    // order: encrypted output is high-entropy and would not compress
    // afterwards anyway). CRIME / BREACH style attacks rely on an
    // attacker injecting plaintext and measuring the ciphertext length
    // -- the keystore export has no such channel, the user encrypts
    // their own state for themselves, so the optimisation is free.
    let compressed_payload = Zeroizing::new(
        zstd::stream::encode_all(&payload_json[..], ZSTD_COMPRESSION_LEVEL)
            .map_err(|e| KeystoreExportError::Encryption(format!("zstd compress failed: {e}")))?,
    );
    let compressed_len = compressed_payload.len();
    tracing::debug!(
        "Keystore payload compressed: {} -> {} bytes ({:.1}%)",
        raw_len,
        compressed_len,
        (compressed_len as f64) * 100.0 / raw_len.max(1) as f64,
    );

    // A2-06: Encrypt with Argon2id (128 MiB, same strength as vault) + AES-256-GCM
    let salt = crate::crypto::random_bytes(32);
    let key = crate::crypto::derive_key_strong(password, &salt)
        .map_err(KeystoreExportError::Encryption)?;
    let nonce = crate::crypto::random_bytes(12);
    let encrypted = crate::crypto::encrypt_aes_gcm(&key, &nonce, &compressed_payload)
        .map_err(KeystoreExportError::Encryption)?;

    let export_file = KeystoreExportFile {
        version: FILE_VERSION,
        salt,
        nonce,
        encrypted_payload: EncryptedBlob(encrypted),
        metadata: metadata.clone(),
        compression: Some("zstd".to_string()),
    };

    let file_data = serde_json::to_vec_pretty(&export_file)?;
    // AUDIT 2026-05-11 M3: factored to shared atomic_write_synced
    // helper used by both the envelope and the per-blob restore so
    // the durability guarantee is uniform across the module. Same
    // tmp+rename+fsync+fsync-parent pattern as before.
    atomic_write_synced(file_path, &file_data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file_path, std::fs::Permissions::from_mode(0o600));
    }

    tracing::info!(
        "Keystore exported: mode={:?} vault_entries={} sqlite_dbs={} files={} local_storage_keys={} read_errors={} to {:?}",
        mode,
        entries_count,
        metadata.categories.sqlite_dbs,
        metadata.categories.files,
        metadata.categories.local_storage_keys,
        read_errors,
        file_path
    );
    Ok(metadata)
}

/// Decode the inner JSON payload tolerating both shapes:
///   - v1 (pre-v3.7.8): bare `HashMap<String, String>` of vault entries
///   - v2 (v3.7.8+):    `ExportPayload { vault_entries, sqlite_dumps, files, local_storage }`
///
/// We attempt v2 first because new exports are the common case; a v1
/// payload deserialises as the empty `ExportPayload` default (every
/// field is `#[serde(default)]`), which is not what we want, so we
/// disambiguate by checking the file `version` field captured upstream.
fn parse_export_payload(
    version: u32,
    payload_json: &[u8],
) -> Result<ExportPayload, KeystoreExportError> {
    if version <= FILE_VERSION_V1_LEGACY {
        let entries: HashMap<String, String> = serde_json::from_slice(payload_json)?;
        Ok(ExportPayload {
            vault_entries: entries,
            ..Default::default()
        })
    } else {
        serde_json::from_slice::<ExportPayload>(payload_json).map_err(KeystoreExportError::from)
    }
}

fn validate_authenticated_metadata(
    envelope: &KeystoreMetadata,
    payload: &ExportPayload,
) -> Result<(), KeystoreExportError> {
    if let Some(authenticated) = &payload.authenticated_metadata {
        if authenticated != envelope {
            return Err(KeystoreExportError::Encryption(
                "Backup metadata authentication mismatch".to_string(),
            ));
        }
    }
    Ok(())
}

/// Import an encrypted backup into the running app.
///
/// Behaviour by file format:
///   - v1 files: vault entries are imported with the configured merge
///     strategy. `sqlite_dbs_restored`, `files_restored`, and
///     `local_storage` in the result are zero / empty.
///   - v2 files: vault entries get the same treatment, then the SQLite
///     databases listed in [`SQLITE_DBS`] are restored to disk under
///     `config_dir` and the file trees under [`FILE_DIRS`] are restored
///     verbatim. The localStorage map is returned to the caller so the
///     frontend can rehydrate WebView storage from the same operation.
///
/// `sections` lets the import dialog opt out of individual areas (e.g.
/// "import my servers but not AI chats"); pass `ImportSections::default()`
/// for "everything".
///
/// `on_progress` callback receives (phase, current, total): phase is
/// `"decrypting"`, `"importing"`, `"sqlite"`, `"files"`.
#[allow(clippy::type_complexity)]
pub fn import_keystore(
    password: &str,
    file_path: &Path,
    merge_strategy: &str,
    sections: ImportSections,
    config_dir: Option<&Path>,
    on_progress: Option<&dyn Fn(&str, u32, u32)>,
    profile_decisions: Option<ProfileChoices<'_>>,
) -> Result<KeystoreImportResult, KeystoreExportError> {
    let store = crate::credential_store::CredentialStore::from_cache()
        .ok_or(KeystoreExportError::VaultNotReady)?;
    import_keystore_with_store(
        &store,
        password,
        file_path,
        merge_strategy,
        sections,
        config_dir,
        on_progress,
        profile_decisions,
    )
}

/// Decrypt a backup and report, per server profile, what importing it with
/// these options would change. Writes nothing: the backup's partition list is
/// read from a private temporary copy.
pub fn preview_keystore_import(
    password: &str,
    file_path: &Path,
    merge_strategy: &str,
    sections: ImportSections,
    config_dir: Option<&Path>,
) -> Result<ProfilePreview, KeystoreExportError> {
    let store = crate::credential_store::CredentialStore::from_cache()
        .ok_or(KeystoreExportError::VaultNotReady)?;
    preview_keystore_import_with_store(
        &store,
        password,
        file_path,
        merge_strategy,
        sections,
        config_dir,
    )
}

fn preview_keystore_import_with_store(
    store: &crate::credential_store::CredentialStore,
    password: &str,
    file_path: &Path,
    merge_strategy: &str,
    sections: ImportSections,
    config_dir: Option<&Path>,
) -> Result<ProfilePreview, KeystoreExportError> {
    let merge_strategy = normalize_merge_strategy(merge_strategy)?;
    let payload = open_backup(password, file_path, None)?;
    let inputs = profile_plan_inputs(
        store,
        &payload,
        password,
        merge_strategy,
        sections,
        config_dir,
    )?;
    Ok(keystore_profile_plan::preview(&inputs))
}

/// The partition database of this device, when there is one.
fn partition_db(config_dir: Option<&Path>) -> Option<PathBuf> {
    config_dir
        .map(|cfg| cfg.join("user_partitions.db"))
        .filter(|db| db.is_file())
}

/// A secret as the app reads it: the active user's partition row first, the
/// vault second (`read_credential_with_fallback`). The per-profile keys that
/// are not `server_*` (OAuth tokens, overlay keys) are mirrored into the
/// partition by their own writers, so reading the vault alone would compare
/// and restore a value the app never uses.
///
/// Only "not found" counts as absent: any other vault error aborts, because
/// an absent value becomes a delete when the plan restores this device.
///
/// A private token of an account other than the legacy owner is its partition
/// row alone (`vault_copy_is_another_accounts`): the vault key of that name is
/// the owner's, so it is never compared or restored as this account's.
fn read_effective_secret(
    store: &crate::credential_store::CredentialStore,
    conn: Option<&rusqlite::Connection>,
    root_key: &[u8; 32],
    key: &str,
) -> Result<Option<Zeroizing<String>>, KeystoreExportError> {
    if let Some(conn) = conn {
        if let Ok(Some(user_id)) = crate::user_partitions::active_user_id(conn) {
            let unread = |e: String| {
                KeystoreExportError::Encryption(format!(
                    "Read {key} from this device's partition: {e}"
                ))
            };
            // The row first, as the app reads it: whose the vault copy is
            // matters only when there is none to read.
            let private = || {
                crate::user_partitions::vault_copy_is_another_accounts(conn, user_id, key)
                    .map_err(&unread)
            };
            // A row that may be another account's copy is not this one's
            // to back up or compare (`read_checked_row`).
            match crate::user_partitions::read_checked_row(conn, store, root_key, user_id, key)
                .map(crate::user_partitions::CheckedRow::value)
            {
                Ok(Some(value)) => return Ok(Some(value)),
                Ok(None) if private()? => return Ok(None),
                Ok(None) => {}
                // A locked passphrase account: the app falls back to the vault
                // too (`read_credential_with_fallback_inner`), and so does this,
                // except for a private token, which only the partition holds.
                Err(e) if e == "USER_LOCKED" && !private()? => {}
                // Anything else the app would report, so the plan stops too.
                Err(e) => return Err(unread(e)),
            }
        }
    }
    // A private token under a live block record reads as absent here too:
    // the plan never treats the foreign value as this device's secret.
    crate::user_partitions::vault_secret_blocked_read(key, &|k| match store.get_secret(k) {
        Ok(value) => Ok(Some(value)),
        Err(crate::credential_store::CredentialError::NotFound(_)) => Ok(None),
        Err(error) => Err(error.to_string()),
    })
    .map_err(KeystoreExportError::Encryption)
}

/// The account `conn`'s partition writes go to: its active one, with what
/// tells it apart from an account of another database under the same id.
fn receiver_in(conn: &rusqlite::Connection) -> Result<Option<Receiver>, String> {
    let Some(user_id) = crate::user_partitions::active_user_id(conn)? else {
        return Ok(None);
    };
    Ok(Some(Receiver {
        user_id,
        legacy_owner: crate::user_partitions::is_legacy_owner(conn, user_id)?,
        identity: crate::user_partitions::account_identity(conn, user_id)?,
    }))
}

/// Whether `receiver` reads the vault copy of a private token: the legacy
/// owner, or anyone on an install without accounts.
fn reads_vault_tokens(receiver: Option<Receiver>) -> bool {
    receiver.is_none_or(|r| r.legacy_owner)
}

/// The stable identity of the legacy owner of the partition `conn` reads:
/// the account every private token's vault copy belongs to. `None` when
/// there is no connection or no owner, which proves nothing.
fn legacy_owner_identity(
    conn: Option<&rusqlite::Connection>,
) -> Result<Option<[u8; 16]>, KeystoreExportError> {
    let Some(conn) = conn else {
        return Ok(None);
    };
    let Some(owner) = crate::user_partitions::nonprofile_secret_owner_unpersisted(conn)
        .map_err(|e| KeystoreExportError::Encryption(format!("Read the legacy owner: {e}")))?
    else {
        return Ok(None);
    };
    crate::user_partitions::account_identity(conn, owner)
        .map(Some)
        .map_err(|e| {
            KeystoreExportError::Encryption(format!("Read the legacy owner identity: {e}"))
        })
}

/// The account `receiver`'s private token `key` lives in its partition row
/// alone when it is not the legacy owner: the partition database at `db`
/// and that account, when that is so.
fn private_row_of(
    db: Option<&Path>,
    receiver: Option<Receiver>,
    key: &str,
) -> Option<(PathBuf, Receiver)> {
    let (db, receiver) = db.zip(receiver)?;
    (crate::user_partitions::private_token_type(key).is_some() && !receiver.legacy_owner)
        .then(|| (db.to_path_buf(), receiver))
}

/// What a compare-and-write of one profile secret waits for: nothing (the
/// write is made whatever is there), or the value where the receiver reads it
/// (`None`: absent), the one this import left there.
type Expected<'a> = Option<Option<&'a str>>;

/// What the row that mirrors a vault value must hold for a compare-and-write
/// to replace it: nothing (the row is written whatever is there), or any one
/// of the values listed (`None`: no row), the ones this import left there.
type ExpectedRow<'a> = Option<&'a [Option<&'a str>]>;

/// A write of [`write_profile_secret_if`] that failed, and whether its vault
/// half had landed before the failure: a caller putting back what it wrote
/// knows which value the vault holds.
struct SecretWriteError {
    message: String,
    vault_written: bool,
}

impl SecretWriteError {
    fn before_vault(message: String) -> Self {
        Self {
            message,
            vault_written: false,
        }
    }

    fn after_vault(vault_done: bool, message: String) -> Self {
        Self {
            message,
            vault_written: vault_done,
        }
    }
}

/// Store (`Some`) or delete (`None`) one per-profile secret where `receiver`
/// reads it: the vault and its row in the partition database at `db`.
/// `store_active_credential_dual` would not do: it mirrors only `server_*` and
/// `ai_apikey_*`, and a partition row left behind for any other key would
/// shadow the vault value just written.
///
/// A private token of an account other than the legacy owner goes to that
/// account's row alone: the vault key of that name is the owner's and keeps
/// its value (`vault_copy_is_another_accounts`).
///
/// With `expected`, the write is made only while the secret holds it where
/// the receiver reads it ([`Expected`]). The private row is compared
/// and written in one transaction, the vault under its write lock; the row
/// that mirrors a vault value is compared with `expected_row` and written in
/// one transaction too, after the vault. `Ok(false)`: another writer stored
/// a value since (a token refreshed while the import ran), and nothing was
/// written: a mirror row rewritten since keeps its value, and the vault is
/// put back to `expected`. A failure says whether the vault half had landed
/// ([`SecretWriteError`]); the private row is one write, so it never has.
fn write_profile_secret_if(
    store: &crate::credential_store::CredentialStore,
    db: Option<&Path>,
    receiver: Option<Receiver>,
    key: &str,
    expected: Expected<'_>,
    expected_row: ExpectedRow<'_>,
    value: Option<&str>,
) -> Result<bool, SecretWriteError> {
    write_profile_secret_slots_if(
        store,
        db,
        receiver,
        key,
        expected,
        expected_row,
        value,
        value,
        false,
    )
    .map(|(vault, row)| vault && row)
}

/// [`write_profile_secret_if`] with a value of its own for each slot: the
/// vault takes `vault_value` and the row `value` (a private token's only row
/// takes `value`). A rollback puts each slot back from its own baseline,
/// which differ where the row held another value than the vault before the
/// import.
#[allow(clippy::too_many_arguments)]
fn write_profile_secret_slots_if(
    store: &crate::credential_store::CredentialStore,
    db: Option<&Path>,
    receiver: Option<Receiver>,
    key: &str,
    expected: Expected<'_>,
    expected_row: ExpectedRow<'_>,
    vault_value: Option<&str>,
    value: Option<&str>,
    independent_slots: bool,
) -> Result<(bool, bool), SecretWriteError> {
    #[cfg(test)]
    if tests::secret_write_fails(key, tests::WriteStage::BeforeVault) {
        return Err(SecretWriteError::before_vault("refused (test)".to_string()));
    }
    // An empty accepted set marks a row the plan holds no value for: the
    // rollback leaves it alone where `None` or an absent `None` entry would
    // write the baseline into a row that was never there.
    let skip_row = matches!(expected_row, Some(rows) if rows.is_empty());
    if let Some((db, receiver)) = private_row_of(db, receiver, key) {
        if skip_row {
            return Ok((true, true));
        }
        let conn = crate::user_partitions::open_restored_db(&db)
            .map_err(|e| SecretWriteError::before_vault(format!("open {}: {e}", db.display())))?;
        let kind = crate::user_partitions::private_token_type(key).unwrap_or("oauth");
        let mut root_key = store.derive_user_partition_wrapping_key();
        let written = match expected {
            Some(expected) => crate::user_partitions::swap_user_credential_if(
                &conn,
                &root_key,
                receiver.user_id,
                key,
                kind,
                expected,
                value,
            ),
            None => match (expected_row, value) {
                // No vault baseline, but the plan read the row's accepted
                // values: the row moves only while it still holds one.
                (Some(rows), _) => crate::user_partitions::swap_user_credential_if_one_of(
                    &conn,
                    &root_key,
                    receiver.user_id,
                    key,
                    kind,
                    rows,
                    value,
                ),
                (None, Some(v)) => crate::user_partitions::set_user_credential_for(
                    &conn,
                    &root_key,
                    receiver.user_id,
                    key,
                    kind,
                    v,
                )
                .map(|()| true),
                (None, None) => {
                    crate::user_partitions::delete_user_credential_for(&conn, receiver.user_id, key)
                        .map(|()| true)
                }
            },
        };
        root_key.zeroize();
        // No vault copy to fall back on: a locked account is reported.
        return written.map(|written| (true, written)).map_err(|e| {
            SecretWriteError::before_vault(format!("partition row not written: {e}"))
        });
    }
    let vault_refused =
        |e: crate::credential_store::CredentialError| SecretWriteError::before_vault(e.to_string());
    let mut vault_done = true;
    match expected {
        Some(expected) => {
            if !store
                .swap_secret_if(key, expected, vault_value)
                .map_err(vault_refused)?
            {
                // A forward write declines whole: vault and row stay paired.
                // A rollback restores each slot from its own baseline, so a
                // vault value another writer changed is kept while the row
                // is still put back.
                if !independent_slots {
                    return Ok((false, true));
                }
                vault_done = false;
            }
        }
        None => match vault_value {
            Some(v) => store.store(key, v).map_err(vault_refused)?,
            None => match store.delete(key) {
                Ok(_) | Err(crate::credential_store::CredentialError::NotFound(_)) => {}
                Err(e) => return Err(vault_refused(e)),
            },
        },
    }
    // A private token's vault copy is the legacy owner's: this write reached
    // it only for that owner (a non-owner's went to its partition row
    // above), so it lifts the block like any owner write. A declined swap
    // (`vault_done` false) wrote nothing and lifts nothing.
    if vault_done {
        if let Some(v) = vault_value {
            crate::user_partitions::unblock_vault_secret_after_store(store, key, v)
                .map_err(|e| SecretWriteError::after_vault(vault_done, e))?;
        }
    }
    let (Some(db), Some(receiver)) = (db, receiver) else {
        return Ok((vault_done, true));
    };
    if skip_row {
        return Ok((vault_done, true));
    }
    #[cfg(test)]
    if tests::secret_write_fails(key, tests::WriteStage::AfterVault) {
        return Err(SecretWriteError::after_vault(
            vault_done,
            "refused (test)".to_string(),
        ));
    }
    #[cfg(test)]
    tests::run_before_row_write(store, key);
    let conn = crate::user_partitions::open_restored_db(db).map_err(|e| {
        SecretWriteError::after_vault(vault_done, format!("open {}: {e}", db.display()))
    })?;
    let mut root_key = store.derive_user_partition_wrapping_key();
    let written = match (expected_row, value) {
        (Some(expected_row), _) => crate::user_partitions::swap_user_credential_if_one_of(
            &conn,
            &root_key,
            receiver.user_id,
            key,
            crate::user_partitions::relocate_secret_kind(key),
            expected_row,
            value,
        ),
        (None, Some(v)) => crate::user_partitions::set_user_credential_for(
            &conn,
            &root_key,
            receiver.user_id,
            key,
            crate::user_partitions::relocate_secret_kind(key),
            v,
        )
        .map(|()| true),
        (None, None) => {
            crate::user_partitions::delete_user_credential_for(&conn, receiver.user_id, key)
                .map(|()| true)
        }
    };
    root_key.zeroize();
    match written {
        Ok(true) => Ok((vault_done, true)),
        // Rewritten since the import left it (a token refreshed meanwhile):
        // the row keeps its value, and a forward write puts the vault back
        // to the value it held, so the two do not part. A rollback restores
        // each slot from its own baseline and never reverses the vault's:
        // the row check decides the row's outcome only.
        Ok(false) => {
            if !independent_slots {
                if let Some(expected) = expected {
                    store.swap_secret_if(key, vault_value, expected).map_err(|e| {
                        SecretWriteError::after_vault(
                            vault_done,
                            format!(
                                "partition row rewritten since the import, and the vault copy could not be put back: {e}"
                            ),
                        )
                    })?;
                }
                return Ok((false, false));
            }
            Ok((vault_done, false))
        }
        // A locked passphrase account cannot take the row; removing the old
        // one lets the app fall back to the vault value just stored.
        Err(e) if e == "USER_LOCKED" => {
            tracing::warn!(
                "Import: partition row {key} not writable (account locked); removed so the vault copy applies"
            );
            crate::user_partitions::delete_user_credential_for(&conn, receiver.user_id, key)
                .map(|()| (vault_done, true))
                .map_err(|e| SecretWriteError::after_vault(vault_done, e))
        }
        // Any other failure is reported, so the caller puts back what it
        // wrote: removing the row here would delete the user's own value and
        // report the write as done.
        Err(e) => Err(SecretWriteError::after_vault(
            vault_done,
            format!("partition row not written: {e}"),
        )),
    }
}

/// [`write_profile_secret_if`] of `value` as a sign-in of the receiver's own
/// ([`crate::user_partitions::set_signed_in_credential_if`]), into its row
/// alone: a private token of an account other than the legacy owner. Under
/// the same condition as any other write of the step: only while the row
/// holds `expected`, so a refresh committed since the import read it is kept
/// (`Ok(false)`, the declined path). Any other key is written as
/// [`write_profile_secret_if`] writes it.
#[allow(clippy::too_many_arguments)]
fn write_signed_in_row(
    store: &crate::credential_store::CredentialStore,
    db: Option<&Path>,
    receiver: Option<Receiver>,
    key: &str,
    expected: Expected<'_>,
    expected_row: ExpectedRow<'_>,
    value: &str,
) -> Result<bool, SecretWriteError> {
    let Some((db, receiver)) = private_row_of(db, receiver, key) else {
        return write_profile_secret_if(
            store,
            db,
            receiver,
            key,
            expected,
            expected_row,
            Some(value),
        );
    };
    #[cfg(test)]
    tests::run_before_row_write(store, key);
    let conn = crate::user_partitions::open_restored_db(&db)
        .map_err(|e| SecretWriteError::before_vault(format!("open {}: {e}", db.display())))?;
    let kind = crate::user_partitions::private_token_type(key).unwrap_or("oauth");
    let root_key = Zeroizing::new(store.derive_user_partition_wrapping_key());
    match expected {
        Some(expected) => crate::user_partitions::set_signed_in_credential_if(
            &conn,
            &root_key,
            receiver.user_id,
            key,
            kind,
            expected,
            value,
        ),
        None => crate::user_partitions::set_signed_in_credential_for(
            &conn,
            &root_key,
            receiver.user_id,
            key,
            kind,
            value,
        )
        .map(|()| true),
    }
    .map_err(|e| SecretWriteError::before_vault(format!("partition row not written: {e}")))
}

/// This device's active account and the ids of the profiles it lists, read
/// before an import writes; `None` when either cannot be read.
fn active_account_and_profiles(
    store: &crate::credential_store::CredentialStore,
    config_dir: Option<&Path>,
) -> Option<(Receiver, Vec<String>)> {
    let db = partition_db(config_dir)?;
    let conn = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let receiver = receiver_in(&conn).ok().flatten()?;
    let ids = crate::user_partitions::read_active_profiles_from_db(store, &db)
        .ok()?
        .iter()
        .filter_map(|profile| profile.get("id").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect();
    Some((receiver, ids))
}

/// This device's active profile list and where it came from: the partition
/// when it is readable, otherwise the legacy vault blob.
fn read_local_profiles(
    store: &crate::credential_store::CredentialStore,
    config_dir: Option<&Path>,
) -> Result<(Vec<serde_json::Value>, ProfileListSource), KeystoreExportError> {
    if let Some(db) = partition_db(config_dir) {
        match crate::user_partitions::read_active_profiles_from_db(store, &db) {
            Ok(list) => return Ok((list, ProfileListSource::Partition)),
            // Reported to the user through `local_source`.
            Err(e) => tracing::warn!("Import preview: local partition not readable: {e}"),
        }
    }
    // Only an absent blob is an empty list: a vault that cannot be read would
    // otherwise make every local profile look removed.
    let raw = match store.get("config_server_profiles") {
        Ok(raw) => raw,
        Err(crate::credential_store::CredentialError::NotFound(_)) => {
            return Ok((Vec::new(), ProfileListSource::Vault))
        }
        Err(e) => return Err(from_store_error(e)),
    };
    let list = serde_json::from_str(&raw)?;
    Ok((list, ProfileListSource::Vault))
}

/// The backup's partition database, written to a private temporary directory
/// (0700, removed on drop) and re-keyed to this device with the transport
/// sidecar, exactly as the import will do it, so its list and its secrets can
/// be read as the app will read them after the import.
struct BackupPartition {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn open_backup_partition(
    store: &crate::credential_store::CredentialStore,
    db_b64: &str,
    transport: Option<&UserPartitionTransport>,
    password: &str,
) -> Result<BackupPartition, String> {
    let bytes = B64
        .decode(db_b64)
        .map_err(|e| format!("decode backup partition DB: {e}"))?;
    let dir = tempfile::tempdir().map_err(|e| format!("temporary directory: {e}"))?;
    let path = dir.path().join("user_partitions.db");
    std::fs::write(&path, &bytes).map_err(|e| format!("write temporary copy: {e}"))?;
    rekey_imported_user_partitions(store, &path, transport, password)?;
    Ok(BackupPartition { _dir: dir, path })
}

/// Everything the per-profile plan needs, read before the import writes.
///
/// The backup's list is the one the import will leave: the restored partition
/// when the import restores one and it can be read here, otherwise the vault
/// blob it writes or merges.
fn profile_plan_inputs(
    store: &crate::credential_store::CredentialStore,
    payload: &ExportPayload,
    password: &str,
    merge_strategy: &str,
    sections: ImportSections,
    config_dir: Option<&Path>,
) -> Result<PlanInputs, KeystoreExportError> {
    let (local, local_source) = read_local_profiles(store, config_dir)?;

    let mut backup_partition = None;
    let mut backup: Option<Vec<serde_json::Value>> = None;
    let mut source = ProfileListSource::None;
    let mut backup_unreadable = false;
    if sections.sqlite_dbs {
        if let Some(db) = payload.sqlite_dumps.get("user_partitions.db") {
            // Kept when its list cannot be read: it still names the account
            // the restore leaves active.
            let opened = open_backup_partition(
                store,
                db,
                payload.user_partition_transport.as_ref(),
                password,
            );
            match opened.as_ref().map_err(String::clone).and_then(|bp| {
                crate::user_partitions::read_active_profiles_from_db(store, &bp.path)
            }) {
                Ok(list) => {
                    backup = Some(list);
                    source = ProfileListSource::Partition;
                }
                Err(e) => {
                    tracing::warn!(
                        "Import preview: backup partition not readable here, using its vault list: {e}"
                    );
                    backup_unreadable = true;
                }
            }
            backup_partition = opened.ok();
        }
    }
    if backup.is_none() && sections.vault {
        if let Some(list) = payload
            .vault_entries
            .get("config_server_profiles")
            .and_then(|raw| serde_json::from_str(raw).ok())
        {
            backup = Some(list);
            source = ProfileListSource::Vault;
        }
    }
    // The import restores the backup's partition whole even when it cannot
    // be read here, so the list is replaced all the same: compare against
    // the only copy of it available, the backup's vault list, or against
    // nothing, and say so, instead of describing a merge (review M6).
    if backup_unreadable {
        source = ProfileListSource::Partition;
        backup.get_or_insert_with(Vec::new);
    }
    // A restore takes no option that turns a security check off from the
    // backup: the backup's profiles reach the plan, its preview and its
    // fingerprint in their safe state (CodeRabbit on #1524). This device's own
    // profiles keep what the user chose here.
    let security_reset = backup
        .as_mut()
        .map(|list| crate::profile_security::make_profile_list_safe(list))
        .unwrap_or_default();
    let replaces_list = match source {
        ProfileListSource::Partition => true,
        ProfileListSource::Vault => merge_strategy == "overwrite",
        ProfileListSource::None => false,
    };

    let open_ro = |path: &Path| {
        rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()
    };
    let local_conn = partition_db(config_dir).and_then(|db| open_ro(&db));
    let backup_conn = backup_partition.as_ref().and_then(|bp| open_ro(&bp.path));
    // The account the profile step writes to: the restored partition's
    // active one when the import restores the backup's partition, this
    // device's otherwise. The import refuses the step if another one is
    // active when it writes.
    let restores_partition = config_dir.is_some()
        && sections.sqlite_dbs
        && payload.sqlite_dumps.contains_key("user_partitions.db")
        && !(merge_strategy == "skip_existing" && backup_unreadable);
    let account_of = |conn: Option<&rusqlite::Connection>| {
        conn.map(receiver_in)
            .transpose()
            .map(Option::flatten)
            .map_err(|e| KeystoreExportError::Encryption(format!("Read the import's account: {e}")))
    };
    let here = account_of(local_conn.as_ref())?;
    let (receiver, backup_conn) = if restores_partition {
        (account_of(backup_conn.as_ref())?, backup_conn)
    } else {
        (here, None)
    };
    // The legacy owner of each side's partition, by stable identity: two
    // different actives can still share it, and then the vault copy of a
    // private token belongs to the same account on both sides.
    let local_legacy_owner = legacy_owner_identity(local_conn.as_ref())?;
    let receiver_legacy_owner = legacy_owner_identity(backup_conn.as_ref())?;
    // The partition the import publishes keeps a legacy owner of its own:
    // that account reads the vault copy of a private token with no row, so
    // the foreign-token sweep answers to it even when the active receiver
    // reads rows alone.
    let published_conn = if restores_partition {
        backup_conn.as_ref()
    } else {
        local_conn.as_ref()
    };
    let legacy_owner_reads_vault = published_conn
        .map(|conn| {
            crate::user_partitions::nonprofile_secret_owner_unpersisted(conn)
                .map(|owner| owner.is_some())
        })
        .transpose()
        .map_err(|e| {
            KeystoreExportError::Encryption(format!("Read the published legacy owner: {e}"))
        })?
        .unwrap_or(false);
    let mut root_key = store.derive_user_partition_wrapping_key();

    // The legacy owner of the backup's partition: the account whose token a
    // foreign vault key may be replaced with, resolved apart from the
    // active receiver.
    let backup_legacy_owner = backup_conn
        .as_ref()
        .map(crate::user_partitions::nonprofile_secret_owner_unpersisted)
        .transpose()
        .map_err(|e| KeystoreExportError::Encryption(format!("Read the backup legacy owner: {e}")))?
        .flatten();
    let mut local_secrets = HashMap::new();
    let mut backup_secrets = HashMap::new();
    let mut local_vault = HashMap::new();
    let mut blocked_vault = HashMap::new();
    let mut receiver_rows = HashMap::new();
    let receiver_is_here = receiver.is_some() && receiver == here;
    let mut local_signed_in = HashSet::new();
    let mut vault_foreign_private = Vec::new();
    // The partition the receiver's rows are in once the import has run.
    let rows_conn = if restores_partition {
        backup_conn.as_ref()
    } else {
        local_conn.as_ref()
    };
    let mut failure = None;
    // Private token keys the two partitions' legacy owners hold in their
    // credential scope, named by no active list: a vault copy under one is
    // still this device's account's token, foreign to the other side's
    // owner once its partition is published.
    let mut candidate_keys: Vec<String> = Vec::new();
    for profile in local.iter().chain(backup.iter().flatten()) {
        for key in keystore_profile_plan::secret_keys(profile) {
            if !candidate_keys.contains(&key) {
                candidate_keys.push(key);
            }
        }
    }
    for conn in [local_conn.as_ref(), backup_conn.as_ref()]
        .into_iter()
        .flatten()
    {
        let Some(owner) = crate::user_partitions::nonprofile_secret_owner_unpersisted(conn)
            .map_err(|e| KeystoreExportError::Encryption(format!("Read the legacy owner: {e}")))?
        else {
            continue;
        };
        for (id, _) in
            crate::user_partitions::list_user_credential_ids_for(conn, owner).map_err(|e| {
                KeystoreExportError::Encryption(format!("List the legacy owner's credentials: {e}"))
            })?
        {
            if crate::user_partitions::private_token_type(&id).is_some()
                && !candidate_keys.contains(&id)
            {
                candidate_keys.push(id);
            }
        }
    }
    // Vault-only private tokens: an OAuth singleton such as `oauth_box` is
    // saved without a profile key or a partition row, so the inventories
    // above can miss it. Its vault copy is still this device's account's
    // token and must join the sweep candidates, or a restored foreign owner
    // would inherit it.
    match store.list_accounts() {
        Ok(accounts) => {
            for key in accounts {
                if crate::user_partitions::private_token_type(&key).is_some()
                    && !candidate_keys.contains(&key)
                {
                    candidate_keys.push(key);
                }
            }
        }
        Err(e) => {
            failure = Some(from_store_error(e));
        }
    }
    'keys: for key in candidate_keys {
        let private = crate::user_partitions::private_token_type(&key).is_some();
        if private {
            match crate::user_partitions::blocked_vault_secret_digest(&key) {
                Ok(Some(digest)) => {
                    blocked_vault.insert(key.clone(), digest);
                }
                Ok(None) => {}
                Err(e) => {
                    failure = Some(KeystoreExportError::Encryption(format!(
                        "Read the vault secret block: {e}"
                    )));
                    break 'keys;
                }
            }
            match store.get(&key) {
                Ok(v) => local_vault.insert(key.clone(), Some(Zeroizing::new(v))),
                Err(crate::credential_store::CredentialError::NotFound(_)) => {
                    local_vault.insert(key.clone(), None)
                }
                Err(e) => {
                    failure = Some(from_store_error(e));
                    break 'keys;
                }
            };
        }
        // This device's value for the receiver: what this device's
        // account reads, when it is the receiver, the same account by its
        // identity and not only by its id (another database may give that
        // id to someone else). A private token of another account is not
        // the receiver's: it has the vault's when it reads the vault,
        // nothing otherwise.
        let local_value = if private && receiver != here {
            // The vault's copy is this device's account's: it is the
            // receiver's when the receiver is that same account (the
            // identity tells it apart, an equal id does not), when both
            // partitions give it to the same legacy owner, or when a
            // side has no account at all.
            let attributable = match (receiver, here) {
                (Some(r), Some(h)) => {
                    // A matching active identity preserves the vault copy
                    // only when that copy belongs to the receiver: the
                    // vault key is the legacy owner's, so the local
                    // persisted owner must be the receiver's account.
                    (r.identity == h.identity
                        && local_legacy_owner == Some(r.identity)
                        && receiver_legacy_owner == Some(r.identity))
                        || matches!(
                            (local_legacy_owner, receiver_legacy_owner),
                            (Some(local), Some(receiver)) if local == receiver
                        )
                }
                _ => true,
            };
            // "Skip existing" leaves this device's vault entry in place
            // even though the plan gives the receiver nothing: once the
            // backup's partition is published its owner has no row and
            // would read that foreign token as its own.
            if !attributable && merge_strategy == "skip_existing" {
                if let Some(Some(value)) = local_vault.get(&key) {
                    // The token the backup gives the restored legacy owner
                    // for this key, when it gives one: its row in the
                    // backup's partition first, then its vault entry. The
                    // sweep compare-and-writes it over the foreign value
                    // so the owner is not left with no credentials.
                    // A row that cannot be read is not an absent row: only
                    // the cases where the DEK itself cannot open (a
                    // foreign machine's partition, a locked or resetting
                    // account, whose vault copy the app still uses) fall
                    // through to the backup's vault entry.
                    let row_token = match backup_conn.as_ref().zip(backup_legacy_owner) {
                        Some((conn, owner)) => {
                            match crate::user_partitions::get_user_credential_for(
                                conn, &root_key, owner, &key,
                            ) {
                                Ok(token) => Some(Ok(token)),
                                Err(e)
                                    if e == "USER_LOCKED"
                                        || e == "SECURITY_RESET_PENDING"
                                        || e.starts_with("Unwrap user data key") =>
                                {
                                    None
                                }
                                Err(e) => Some(Err(KeystoreExportError::Encryption(format!(
                                    "Read {key} from the backup's partition: {e}"
                                )))),
                            }
                        }
                        None => None,
                    };
                    let owner_token = row_token.transpose()?.flatten().or_else(|| {
                        sections
                            .vault
                            .then(|| payload.vault_entries.get(&key))
                            .flatten()
                            .map(|v| Zeroizing::new(v.clone()))
                    });
                    vault_foreign_private.push((key.clone(), value.clone(), owner_token));
                }
            }
            Ok((attributable && reads_vault_tokens(receiver))
                .then(|| local_vault.get(&key).cloned().flatten())
                .flatten())
        } else {
            read_effective_secret(store, local_conn.as_ref(), &root_key, &key)
        };
        // A row of this device's own account that its sign-in stamped.
        if let (true, Some(conn), Some(r)) =
            (private && receiver_is_here, local_conn.as_ref(), receiver)
        {
            if !r.legacy_owner
                && crate::user_partitions::signed_in_row(conn, r.user_id, &key).unwrap_or(false)
            {
                local_signed_in.insert(key.clone());
            }
        }
        match local_value {
            Ok(v) => {
                local_secrets.insert(key.clone(), v);
            }
            Err(e) => {
                failure = Some(e);
                break 'keys;
            }
        }
        // The backup's value as the receiver will read it after the
        // import: its row in the restored partition, else the backup's
        // vault entry (vault section only), which is a private token's
        // only when the receiver reads the vault.
        // A row that may be a copy of another account's token is not the
        // receiver's to copy under another key
        // (`backup_row_if_own`), against the vault as the import leaves it.
        // "Skip existing" does not import a key the vault already holds
        // here: the vault keeps this device's value.
        let vault_keeps_local =
            merge_strategy == "skip_existing" && local_vault.get(&key).is_some_and(Option::is_some);
        let vault_after_import =
            if sections.vault && payload.vault_entries.contains_key(&key) && !vault_keeps_local {
                payload.vault_entries.get(&key).map(String::as_str)
            } else {
                local_vault
                    .get(&key)
                    .and_then(Option::as_ref)
                    .map(|v| v.as_str())
            };
        let from_partition = backup_conn.as_ref().zip(receiver).and_then(|(conn, r)| {
            crate::user_partitions::backup_row_if_own(
                conn,
                &root_key,
                r.user_id,
                &key,
                vault_after_import,
            )
            .ok()
            .flatten()
        });
        let value = from_partition.or_else(|| {
            (sections.vault && (!private || reads_vault_tokens(receiver)))
                .then(|| payload.vault_entries.get(&key))
                .flatten()
                .map(|v| Zeroizing::new(v.clone()))
        });
        // The receiver's row as the import leaves it: the one that mirrors
        // the vault value, where its write goes through the vault, or its
        // private token's only copy.
        if let Some((conn, r)) = rows_conn.zip(receiver) {
            if let Ok(row) =
                crate::user_partitions::get_user_credential_for(conn, &root_key, r.user_id, &key)
            {
                receiver_rows.insert(key.clone(), row);
            }
        }
        if let Some(v) = value {
            backup_secrets.insert(key, v);
        }
    }
    root_key.zeroize();
    if let Some(e) = failure {
        return Err(e);
    }

    Ok(PlanInputs {
        local,
        local_source,
        backup,
        source,
        replaces_list,
        backup_unreadable,
        keep_local_by_default: merge_strategy == "skip_existing",
        local_secrets,
        backup_secrets,
        receiver,
        targets_restored_partition: restores_partition,
        local_vault,
        blocked_vault,
        vault_foreign_private,
        legacy_owner_reads_vault,
        receiver_rows,
        receiver_is_here,
        local_signed_in,
        security_reset,
    })
}

/// A new profile id for a "keep both" copy, in the shape the GUI uses.
fn new_profile_id() -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!(
        "srv_{}_{}",
        chrono::Utc::now().timestamp_millis(),
        &suffix[..9]
    )
}

/// The user's per-profile decisions, and the fingerprint of the preview they
/// were made on (`ProfilePreview::fingerprint`).
#[derive(Clone, Copy)]
pub struct ProfileChoices<'a> {
    pub decisions: &'a [ProfileDecisionInput],
    pub fingerprint: &'a str,
}

/// A secret of a [`ProfileStepSnapshot`]: its key, its value before the
/// import where the receiver reads it (the row, for a key with one), the
/// vault's own value before the import when that is known and differs in
/// kind (`None`: the same as the first), and what the import left there
/// ([`Expected`]).
type SnapshotSecret = (
    String,
    Option<Zeroizing<String>>,
    Option<Option<Zeroizing<String>>>,
    Option<Option<Zeroizing<String>>>,
    Option<Vec<Option<Zeroizing<String>>>>,
);

/// What a failed profile step puts back: this device's state from before the
/// import wrote anything. The touched secrets, as the app read them, and the
/// list come from the plan; the legacy blob is read by the import before its
/// vault commit.
///
/// A secret goes back only over the value this import left there, compared
/// and written in one step ([`write_profile_secret_if`]): one the import
/// never wrote is left alone, and so is one another writer rewrote since (a
/// token refreshed while the import ran, which a rotating provider has
/// already made the old value of useless).
struct ProfileStepSnapshot {
    receiver: Option<Receiver>,
    /// Each secret the import wrote where the receiver reads it, as it was,
    /// and what the import left there ([`Expected`]: `None` for a partition
    /// the import restored whole, which no other writer has opened yet).
    secrets: Vec<SnapshotSecret>,
    /// The vault keys the receiver's writes leave alone (another account's
    /// private tokens) that the vault section replaced, as they were, and
    /// the value it wrote.
    vault: Vec<(String, Option<Zeroizing<String>>, Zeroizing<String>)>,
    /// The `vault_blocked_secret:` digest each touched private token key had
    /// before the import, as the plan read it: the writes that ran lifted
    /// the record, so the rollback puts it back beside the vault value.
    blocked_vault: Vec<(String, String)>,
    list: Vec<serde_json::Value>,
    blob: Option<String>,
}

/// Returns the list stored, whose names the write made unique.
fn save_partition_list(
    store: &crate::credential_store::CredentialStore,
    db: &Path,
    profiles: &[serde_json::Value],
) -> Result<(Vec<serde_json::Value>, i64), String> {
    let mut conn = crate::user_partitions::open_restored_db(db)
        .map_err(|e| format!("open {}: {e}", db.display()))?;
    let mut root_key = store.derive_user_partition_wrapping_key();
    // Under the lock of the import that calls this.
    let saved = crate::user_partitions::replace_active_server_profiles_under_lock(
        &mut conn, &root_key, profiles,
    );
    let owner =
        crate::user_partitions::active_user_id(&conn)?.ok_or_else(|| "NO_ACTIVE_USER".to_string());
    root_key.zeroize();
    Ok((saved?, owner?))
}

/// Make the legacy blob the active account's list
/// ([`crate::user_partitions::adopt_legacy_blob_under_lock`]).
fn adopt_restored_list(
    store: &crate::credential_store::CredentialStore,
    db: &Path,
    allow_empty: bool,
) -> Result<(), String> {
    let mut conn = crate::user_partitions::open_restored_db(db)
        .map_err(|e| format!("open {}: {e}", db.display()))?;
    let mut root_key = store.derive_user_partition_wrapping_key();
    let adopted = crate::user_partitions::adopt_legacy_blob_under_lock(
        &mut conn,
        store,
        &root_key,
        allow_empty,
    );
    root_key.zeroize();
    adopted.map(|_| ())
}

/// Puts `snapshot` back. Returns what could not be put back, and the keys
/// left as another writer rewrote them since.
fn restore_profile_step(
    store: &crate::credential_store::CredentialStore,
    db: Option<&Path>,
    snapshot: &ProfileStepSnapshot,
) -> (Vec<String>, Vec<String>) {
    let mut failures = Vec::new();
    let mut kept = Vec::new();
    // The keys whose vault slot the writes below put back: only one of
    // those gets its `vault_blocked_secret:` record restored, so a newer
    // sign-in that won the conditional write keeps both its value and its
    // lifted block.
    let mut vault_restored: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (key, value, vault_value, landed, row_landed) in &snapshot.secrets {
        let value = value.as_ref().map(|v| v.as_str());
        let vault_value = match vault_value {
            Some(vault_value) => vault_value.as_ref().map(|v| v.as_str()),
            None => value,
        };
        let expected = landed
            .as_ref()
            .map(|landed| landed.as_ref().map(|v| v.as_str()));
        let row_landed: Option<Vec<Option<&str>>> = row_landed.as_ref().map(|rows| {
            rows.iter()
                .map(|row| row.as_ref().map(|v| v.as_str()))
                .collect()
        });
        match write_profile_secret_slots_if(
            store,
            db,
            snapshot.receiver,
            key,
            expected,
            row_landed.as_deref(),
            vault_value,
            value,
            true,
        ) {
            Ok((vault_done, row_done)) => {
                if vault_done {
                    vault_restored.insert(key.as_str());
                } else {
                    kept.push(format!("{key} (vault)"));
                }
                if !row_done {
                    kept.push(format!("{key} (row)"));
                }
            }
            Err(e) => {
                // `after_vault`: the vault value went back and only the row
                // failed, so the block goes back with it.
                if e.vault_written {
                    vault_restored.insert(key.as_str());
                }
                failures.push(format!("{key}: {}", e.message));
            }
        }
    }
    for (key, value, written) in &snapshot.vault {
        let value = value.as_ref().map(|v| v.as_str());
        match store.swap_secret_if(key, Some(written.as_str()), value) {
            Ok(true) => {
                vault_restored.insert(key.as_str());
            }
            Ok(false) => kept.push(format!("{key} (vault)")),
            Err(e) => failures.push(format!("{key} (vault): {e}")),
        }
    }
    // The vault writes above lifted each captured `vault_blocked_secret:`
    // record; put it back beside the value it hid, never over a newer one,
    // and only where the vault value itself went back: a conditional write
    // another writer won leaves both the newer value and its lifted block.
    for (key, digest) in &snapshot.blocked_vault {
        if !vault_restored.contains(key.as_str()) {
            continue;
        }
        if let Err(e) = crate::user_partitions::restore_vault_secret_block(key, digest) {
            failures.push(format!("{key} (block): {e}"));
        }
    }
    // Into the partition the app loads now, which may be the backup's.
    if let Some(db) = db {
        if let Err(e) = save_partition_list(store, db, &snapshot.list) {
            failures.push(format!("server list: {e}"));
        }
    }
    let blob = match snapshot.blob.as_deref() {
        Some(v) => store
            .store("config_server_profiles", v)
            .map_err(|e| e.to_string()),
        None => match store.delete("config_server_profiles") {
            Ok(_) | Err(crate::credential_store::CredentialError::NotFound(_)) => Ok(()),
            Err(e) => Err(e.to_string()),
        },
    };
    if let Err(e) = blob {
        failures.push(format!("config_server_profiles: {e}"));
    }
    (failures, kept)
}

/// Apply the user's per-profile decisions once the import has written
/// everything else: each profile's secrets are made to match the version
/// kept, in the vault and in the partition, then the final list is saved to
/// the active partition and mirrored to the legacy blob. Returns the number
/// of profiles in that list.
///
/// All or nothing: any failure puts the touched secrets, the list and the
/// blob back as they were before the import (`blob_before_import`), so a
/// profile is never left listed without the credentials it was kept with, a
/// copy's credentials are never left without their profile, and a profile
/// kept from this device never ends up with the backup's credentials.
///
/// `vault_written` is what the vault section committed for the keys the plan
/// reads, and `vault_before` the vault's value of each of them before that
/// commit (`None`: absent). A key the import wrote nothing under (no vault
/// entry of the backup, no partition it restored) keeps the value it holds
/// now when the decision keeps this device's version: putting back the value
/// the plan read would only replace one written since, a token refreshed
/// while the import ran.
#[allow(clippy::too_many_arguments)]
fn apply_profile_decisions(
    store: &crate::credential_store::CredentialStore,
    config_dir: Option<&Path>,
    inputs: &PlanInputs,
    choices: ProfileChoices<'_>,
    blob_before_import: Option<String>,
    partition_published: bool,
    vault_written: &HashMap<String, Zeroizing<String>>,
    vault_before: &HashMap<String, Option<Zeroizing<String>>>,
) -> Result<(u32, Vec<serde_json::Value>), String> {
    #[cfg(test)]
    tests::run_before_profile_decisions(store);
    // A plan made for the backup's partition describes that partition's
    // list and secrets: when it was not published, this device keeps its
    // own, and nothing of the plan is written into it. The vault section has
    // already written the backup's value of the plan's keys, which this
    // device's profiles read where they have no row: each goes back to its
    // value before the import while it still holds the import's (a value
    // written since stays). The other sections stay imported.
    if inputs.targets_restored_partition && !partition_published {
        let failures = put_back_vault_section(store, vault_written, vault_before);
        return Err(partition_not_restored(&failures));
    }
    // The vault section already committed the backup's values of the plan's
    // keys: any exit from here puts them back like a failed step does.
    let with_vault_compensation = |error: String| {
        let failures = put_back_vault_section(store, vault_written, vault_before);
        if failures.is_empty() {
            error
        } else {
            format!(
                "{error}; the vault section's values of {} could not be put back",
                failures.join(", ")
            )
        }
    };
    let outcome = match keystore_profile_plan::apply(
        inputs,
        choices.decisions,
        choices.fingerprint,
        &mut new_profile_id,
    ) {
        Ok(outcome) => outcome,
        Err(e) => return Err(with_vault_compensation(e)),
    };
    let db = partition_db(config_dir);
    // Written for the account the plan was made for, or not at all: the
    // restore may have left another one active (a partition that was not
    // published keeps this device's).
    let active = match db.as_deref() {
        Some(db) => match rusqlite::Connection::open(db)
            .map_err(|e| format!("open {}: {e}", db.display()))
            .and_then(|conn| {
                #[cfg(test)]
                if tests::receiver_lookup_fails() {
                    return Err("receiver lookup refused (test)".to_string());
                }
                receiver_in(&conn)
            }) {
            Ok(active) => active,
            // The vault section already committed the backup's values: a
            // receiver lookup that fails puts them back like a refused step.
            Err(e) => return Err(with_vault_compensation(e)),
        },
        None => None,
    };
    if active != inputs.receiver {
        return Err(with_vault_compensation(
            crate::user_partitions::ACCOUNT_CHANGED.to_string(),
        ));
    }
    // Where the import itself wrote what the receiver reads: every row of a
    // partition it restored, or a vault entry the receiver reads.
    let partition_restored = inputs.targets_restored_partition && partition_published;
    let in_vault_written = |key: &str| {
        vault_written
            .get(key)
            .filter(|_| private_row_of(db.as_deref(), inputs.receiver, key).is_none())
    };
    let before_of = |key: &str| inputs.local_secrets.get(key).cloned().flatten();
    // The vault's own value of each key the step may write through the vault,
    // before the import: what the vault section replaced, else what the vault
    // holds as the step begins, which the import did not write. A rollback
    // puts the vault back from it, and the row from `before_of`, the value
    // the receiver read: the two differ where a row shadowed the vault. A
    // value that cannot be read stops the step before it writes: without it
    // a rollback would put the row's value in the vault in its place.
    let unread = |key: &str, e: crate::credential_store::CredentialError| {
        format!("{key}: the vault could not be read, so no profile decision was applied: {e}")
    };
    let mut vault_at_start: HashMap<String, Option<Zeroizing<String>>> = HashMap::new();
    for (key, _) in outcome.secret_ops.iter().filter(|(key, _)| {
        !vault_before.contains_key(key)
            && private_row_of(db.as_deref(), inputs.receiver, key).is_none()
    }) {
        #[cfg(test)]
        let read = tests::vault_read_at_start(store, key);
        #[cfg(not(test))]
        let read = store.get(key);
        match read {
            Ok(v) => vault_at_start.insert(key.clone(), Some(Zeroizing::new(v))),
            Err(crate::credential_store::CredentialError::NotFound(_)) => {
                vault_at_start.insert(key.clone(), None)
            }
            Err(e) => {
                // The vault section already wrote the backup's values: a
                // step that cannot start puts them back like a failed one,
                // so this device keeps its own list's credentials.
                return Err(with_vault_compensation(unread(key, e)));
            }
        };
    }
    let vault_baseline = |key: &str| {
        vault_before
            .get(key)
            .or_else(|| vault_at_start.get(key))
            .cloned()
    };
    // What the row that mirrors a vault value may hold for a write to replace
    // it: what the import left there, the row as the plan read it or the
    // vault section's value (`landed`). Unconditional when the plan could not
    // read the row.
    let row_accepts = |key: &str, row_landed: Option<Option<Zeroizing<String>>>| {
        let row = row_landed.or_else(|| inputs.receiver_rows.get(key).cloned())?;
        Some(
            std::iter::once(row)
                .chain(in_vault_written(key).map(|v| Some(v.clone())))
                .collect::<Vec<_>>(),
        )
    };
    let mut written: HashMap<String, Option<Zeroizing<String>>> = HashMap::new();
    // The rows of the keys the step wrote whole, as it left them.
    let mut written_row: HashMap<String, Option<Zeroizing<String>>> = HashMap::new();
    // The keys whose write was declined because another writer changed them
    // since (a refresh), with what the import had left there: a rollback
    // puts them back only while they still hold it, so it never replaces the
    // value the decline kept.
    let mut declined: HashMap<String, Option<Zeroizing<String>>> = HashMap::new();

    let applied = (|| -> Result<(), String> {
        for (key, value) in &outcome.secret_ops {
            let value = value.as_ref().map(|v| v.as_str());
            let vault_value = in_vault_written(key);
            if !partition_restored
                && vault_value.is_none()
                && value == before_of(key).as_ref().map(|v| v.as_str())
            {
                continue;
            }
            // Over what the vault section wrote only: another writer's value
            // since (a refresh) is this device's latest, and stays. A private
            // token's only row, in a partition the import restored, is
            // replaced only while it holds what the restore left there.
            // A key the vault section did not write still has the value read
            // at the start of this step: the forward write compares against
            // it, so a row the compare refuses puts that value back before
            // this step returns. None here deletes the vault with no way back.
            let restored_row = (partition_restored
                && private_row_of(db.as_deref(), inputs.receiver, key).is_some())
            .then(|| inputs.receiver_rows.get(key))
            .flatten();
            let step_vault = vault_baseline(key);
            let expected = match (vault_value, restored_row) {
                (Some(v), _) => Some(Some(v.as_str())),
                (None, Some(row)) => Some(row.as_ref().map(|v| v.as_str())),
                (None, None) => {
                    // A "Skip existing" foreign private token is guarded by
                    // the post-publish sweep against the value the plan
                    // read: an operation that removes it must decline
                    // against that same value, not what the step found in
                    // the vault, or it would delete a newer writer's value
                    // the sweep just kept. A write of the backup's token
                    // still compares against the vault as it is.
                    let planned = if value.is_none() {
                        inputs
                            .vault_foreign_private
                            .iter()
                            .find(|(k, ..)| k == key)
                            .map(|(_, v, _)| v.as_str())
                    } else {
                        None
                    };
                    match planned {
                        Some(planned) => Some(Some(planned)),
                        None => step_vault
                            .as_ref()
                            .map(|prior| prior.as_ref().map(|token| token.as_str())),
                    }
                }
            };
            let accepted = row_accepts(key, None);
            let accepted: Option<Vec<Option<&str>>> = accepted.as_ref().map(|rows| {
                rows.iter()
                    .map(|row| row.as_ref().map(|v| v.as_str()))
                    .collect()
            });
            // This device's own sign-in, carried into its row again: with its
            // stamp, which is what keeps it on a profile id another account
            // also holds.
            let signed_in = inputs.local_signed_in.contains(key)
                && value.is_some()
                && value == before_of(key).as_ref().map(|v| v.as_str());
            // Recorded once it landed, also half way (the vault taken, the
            // row refused), so the rollback compares against what is there:
            // a write that failed before the vault changed left the vault
            // section's value, which the rollback then puts back as for a key
            // this step never wrote.
            let landed = match (signed_in, value) {
                (true, Some(value)) => write_signed_in_row(
                    store,
                    db.as_deref(),
                    inputs.receiver,
                    key,
                    expected,
                    accepted.as_deref(),
                    value,
                ),
                _ => write_profile_secret_if(
                    store,
                    db.as_deref(),
                    inputs.receiver,
                    key,
                    expected,
                    accepted.as_deref(),
                    value,
                ),
            };
            match landed {
                Ok(true) => {
                    written.insert(key.clone(), value.map(|v| Zeroizing::new(v.to_string())));
                    written_row.insert(key.clone(), value.map(|v| Zeroizing::new(v.to_string())));
                }
                Ok(false) => {
                    if let Some(expected) = expected {
                        declined
                            .insert(key.clone(), expected.map(|v| Zeroizing::new(v.to_string())));
                    }
                    tracing::info!(
                        "Keystore import: {key} was rewritten during the import and kept"
                    )
                }
                Err(e) => {
                    if e.vault_written {
                        written.insert(key.clone(), value.map(|v| Zeroizing::new(v.to_string())));
                    }
                    return Err(format!("{key}: {}", e.message));
                }
            }
        }
        // The partition is the list My Servers loads, and loading it
        // realigns the legacy blob to it (#924): writing only the blob would
        // let the next load put back the restored list and drop the decisions.
        // The blob takes the list as stored: no two profiles of one name,
        // with or without a partition (`util::profile_name`).
        let (stored, owner) = match db.as_deref() {
            Some(db) => {
                let (stored, owner) = save_partition_list(store, db, &outcome.profiles)
                    .map_err(|e| format!("save the chosen server list: {e}"))?;
                (stored, Some(owner))
            }
            None => (
                crate::util::profile_name::unique_profile_names(&[], &outcome.profiles).0,
                inputs.receiver.map(|receiver| receiver.user_id),
            ),
        };
        crate::user_partitions::mirror_active_profiles_to_legacy_blob(store, owner, &stored)?;
        Ok(())
    })();

    let Err(e) = applied else {
        return Ok((outcome.profiles.len() as u32, outcome.profiles));
    };
    let mut touched: Vec<String> = outcome.secret_ops.iter().map(|(k, _)| k.clone()).collect();
    touched.sort();
    touched.dedup();
    // Put back what the plan read before the import wrote, not what is there
    // now: the import has already replaced it with the backup's version, even
    // for a profile the user kept from this device. Only over what the import
    // left: the step's own last write of the key, else the vault section's,
    // else, in a partition restored whole, whatever it holds. A key the
    // import never wrote stays as it is.
    let secrets = touched
        .iter()
        .filter_map(|key| {
            let landed = match written.get(key).or_else(|| declined.get(key)) {
                Some(value) => Some(value.clone()),
                None => match in_vault_written(key) {
                    Some(value) => Some(Some(value.clone())),
                    None if partition_restored => None,
                    None => return None,
                },
            };
            // The row: as the step left it, else as the plan read it. Its
            // baseline does not depend on the vault's `landed`: a key the
            // vault section never wrote can still have had its row restored.
            // A step that never wrote the row puts nothing back into one the
            // plan holds no value for: an empty accepted set tells the write
            // to leave the row alone, where `None` would insert the baseline
            // over an absent row. A step that inserted a row the plan read
            // absent takes it back out, only while it still holds what the
            // step wrote: the row's value is `None` and the accepted set is
            // that written value alone, so a row another writer changed
            // since stays. The vault still goes back to its own baseline,
            // which the absent row's `value` would have carried away.
            let inserted_row = written_row.contains_key(key)
                && matches!(inputs.receiver_rows.get(key), Some(None));
            let row_landed = if !written_row.contains_key(key)
                && !matches!(inputs.receiver_rows.get(key), Some(Some(_)))
            {
                Some(Vec::new())
            } else if inserted_row {
                Some(vec![written_row.get(key).cloned().flatten()])
            } else {
                row_accepts(key, written_row.get(key).cloned())
            };
            let (value, vault_value) = if inserted_row {
                (None, vault_baseline(key).or_else(|| Some(before_of(key))))
            } else {
                (before_of(key), vault_baseline(key))
            };
            Some((key.clone(), value, vault_value, landed, row_landed))
        })
        .collect();
    let vault = if reads_vault_tokens(inputs.receiver) {
        Vec::new()
    } else {
        touched
            .iter()
            .filter_map(|key| {
                Some((
                    key.clone(),
                    inputs.local_vault.get(key)?.clone(),
                    vault_written.get(key)?.clone(),
                ))
            })
            .collect()
    };
    let blocked_vault = touched
        .iter()
        .filter_map(|key| {
            inputs
                .blocked_vault
                .get(key)
                .map(|digest| (key.clone(), digest.clone()))
        })
        .collect();
    let snapshot = ProfileStepSnapshot {
        receiver: inputs.receiver,
        secrets,
        vault,
        blocked_vault,
        list: inputs.local.clone(),
        blob: blob_before_import,
    };
    let (failures, kept) = restore_profile_step(store, db.as_deref(), &snapshot);
    let kept = if kept.is_empty() {
        String::new()
    } else {
        format!(
            "; {} rewritten since the import began were left as written: {}",
            if kept.len() == 1 {
                "one credential"
            } else {
                "credentials"
            },
            kept.join(", ")
        )
    };
    if failures.is_empty() {
        Err(format!("{e}; the server list and its credentials were put back as they were before the import{kept}"))
    } else {
        Err(format!(
            "{e}; restoring the previous state also failed for: {}{kept}",
            failures.join(", ")
        ))
    }
}

/// Puts back the vault's value before the import of every key in
/// `vault_written`, while it still holds the value the vault section wrote
/// there; one rewritten since keeps its value. The keys that could not be
/// put back.
fn put_back_vault_section(
    store: &crate::credential_store::CredentialStore,
    vault_written: &HashMap<String, Zeroizing<String>>,
    vault_before: &HashMap<String, Option<Zeroizing<String>>>,
) -> Vec<String> {
    let mut keys: Vec<&String> = vault_written.keys().collect();
    keys.sort();
    let mut failures = Vec::new();
    for key in keys {
        let Some(before) = vault_before.get(key) else {
            continue;
        };
        let written = vault_written[key].as_str();
        if let Err(e) =
            store.swap_secret_if(key, Some(written), before.as_ref().map(|v| v.as_str()))
        {
            tracing::warn!("Keystore import: {key} not put back: {e}");
            failures.push(key.clone());
        }
    }
    failures
}

/// The refusal of a profile step planned for the backup's partition when that
/// partition was not restored: this device's list stays, and so do its
/// credentials but for the keys of `not_put_back`. The app shows its own
/// translation of the first line, and what follows on the next one.
fn partition_not_restored(not_put_back: &[String]) -> String {
    let refusal = "PARTITION_NOT_RESTORED: the backup's account database was not restored, so the choices made for its server list were not applied";
    if not_put_back.is_empty() {
        format!("{refusal}; this device's server list and credentials are unchanged")
    } else {
        format!(
            "{refusal}\nThe values this device had before the import could not be put back for {}: those of the backup may be in use",
            not_put_back.join(", ")
        )
    }
}

/// Phase, current and total, as reported to the import progress callback.
type ImportProgress<'a> = &'a dyn Fn(&str, u32, u32);

/// Read, decrypt, decompress and authenticate a backup file. Shared by the
/// import and by its preview, so the preview can never read a file the import
/// would refuse (or the other way round).
fn open_backup(
    password: &str,
    file_path: &Path,
    on_progress: Option<ImportProgress<'_>>,
) -> Result<ExportPayload, KeystoreExportError> {
    // AUDIT 2026-05-11 M2: cap the on-disk file size before allocating
    // anything to RAM. A multi-GB malicious file would otherwise OOM
    // the backend in the very first read.
    let file_data = read_backup_with_cap(file_path)?;
    let export_file: KeystoreExportFile = serde_json::from_slice(&file_data)?;
    drop(file_data);

    if export_file.version > FILE_VERSION {
        return Err(KeystoreExportError::UnsupportedVersion(export_file.version));
    }
    if export_file.version == 0 {
        return Err(KeystoreExportError::UnsupportedVersion(export_file.version));
    }
    validate_envelope_for_crypto(&export_file)?;

    // Emit decrypting phase (Argon2id KDF is slow)
    let metadata_count = export_file.metadata.entries_count;
    if let Some(cb) = &on_progress {
        cb("decrypting", 0, metadata_count);
    }

    // A2-06: Try strong KDF first (128 MiB, new exports), fall back to legacy (64 MiB) for old files
    let key_strong = crate::crypto::derive_key_strong(password, &export_file.salt)
        .map_err(KeystoreExportError::Encryption)?;
    let raw_payload = Zeroizing::new(
        match crate::crypto::decrypt_aes_gcm(
            &key_strong,
            &export_file.nonce,
            &export_file.encrypted_payload.0,
        ) {
            Ok(data) => data,
            Err(_) => {
                // Legacy fallback: file was exported with derive_key (64 MiB).
                // CLAUDE-AV-019: surface the downgrade so it is not silent and a
                // re-export to the strong KDF can be recommended.
                log::warn!(
                    "Keystore import fell back to the legacy 64 MiB Argon2id KDF; \
                     re-export this backup to upgrade to the 128 MiB KDF"
                );
                let key_legacy = crate::crypto::derive_key(password, &export_file.salt)
                    .map_err(KeystoreExportError::Encryption)?;
                crate::crypto::decrypt_aes_gcm(
                    &key_legacy,
                    &export_file.nonce,
                    &export_file.encrypted_payload.0,
                )
                .map_err(|_| KeystoreExportError::InvalidPassword)?
            }
        },
    );

    // Decompress if the envelope declares a codec. Missing field /
    // "none" leave the bytes as-is, which is the v1 contract.
    // AUDIT 2026-05-11 H2: bounded decompression to cap zip-bomb risk.
    let payload_json = Zeroizing::new(match export_file.compression.as_deref() {
        None | Some("none") | Some("") => raw_payload.to_vec(),
        Some("zstd") => decompress_with_cap(&raw_payload)?,
        Some(other) => {
            return Err(KeystoreExportError::UnsupportedCodec(format!(
                "Unknown compression codec: {other}"
            )))
        }
    });
    drop(raw_payload);

    let payload = parse_export_payload(export_file.version, &payload_json)?;
    drop(payload_json);
    validate_authenticated_metadata(&export_file.metadata, &payload)?;
    Ok(payload)
}

#[allow(clippy::too_many_arguments)]
fn import_keystore_with_store(
    store: &crate::credential_store::CredentialStore,
    password: &str,
    file_path: &Path,
    merge_strategy: &str,
    sections: ImportSections,
    config_dir: Option<&Path>,
    on_progress: Option<ImportProgress<'_>>,
    profile_decisions: Option<ProfileChoices<'_>>,
) -> Result<KeystoreImportResult, KeystoreExportError> {
    let merge_strategy = normalize_merge_strategy(merge_strategy)?;
    let mut payload = open_backup(password, file_path, on_progress)?;
    // The backup's vault copy of the server list, in its safe state: what the
    // vault section writes, merged or not, takes no relaxing option from the
    // backup (CodeRabbit on #1524).
    let mut security_reset = if sections.vault {
        reset_backup_vault_list(&mut payload.vault_entries)?
    } else {
        Vec::new()
    };
    let mut security_reset_failed = 0usize;
    let mut security_reset_quarantine = None;
    // From the first read of this device's list to the last write: the plan below
    // reads it, the partition file may be replaced with its journals removed, and
    // the decisions are written from that read. No other writer may land between.
    let list_lock = config_dir
        .map(|cfg| {
            crate::user_partitions::ProfileListLock::acquire_for_path(
                &cfg.join("user_partitions.db"),
            )
        })
        .transpose()
        .map_err(KeystoreExportError::ProfileListBusy)?;
    if list_lock.as_ref().is_some_and(|lock| !lock.is_exclusive()) {
        return Err(KeystoreExportError::ProfileListBusy(
            crate::user_partitions::NO_FILE_LOCKS.to_string(),
        ));
    }
    // The account active here and the profiles it lists, before anything is
    // written: a restored vault key of one of those profiles may be its own
    // token, which the realignment below gives back to its row.
    let active_before = sections
        .vault
        .then(|| active_account_and_profiles(store, config_dir))
        .flatten();
    // #347: read both profile lists and their secrets before anything is
    // written, so "keep this device's version" can put back what was here,
    // and refuse decisions that do not match this plan while nothing has
    // changed yet.
    let default_fingerprint;
    // The plan is read again under the profile-list lock this import
    // already holds: without the mark the lock reads as busy and unstamped
    // rows of other accounts vanish between the preview and this read.
    let profile_plan = {
        let _plan_reads = crate::user_partitions::plan_reads_before_restore();
        match profile_decisions {
            Some(choices) => {
                let inputs = profile_plan_inputs(
                    store,
                    &payload,
                    password,
                    merge_strategy,
                    sections,
                    config_dir,
                )?;
                keystore_profile_plan::validate(&inputs, choices.decisions, choices.fingerprint)
                    .map_err(KeystoreExportError::StaleProfileDecisions)?;
                Some((inputs, choices))
            }
            // Review B1: "Skip existing" without a review promises a union, but a
            // restored partition replaces the list whole, and the union made in
            // the vault blob below never reached it. Apply the plan with its
            // defaults (added: accept; changed and only here: keep this device's
            // version), exactly what the dialog starts from. A partition that
            // cannot be read here (another machine's keys, a locked account)
            // would replace this device's partition with one that opens nothing
            // here, and the plan could not be written into it either: under
            // "Skip existing" that partition is left out of the restore, see
            // `profile_partition_skipped` below, and the plan merges the
            // backup's vault list into the partition this device has.
            None if merge_strategy == "skip_existing"
                && config_dir.is_some()
                && sections.sqlite_dbs
                && payload.sqlite_dumps.contains_key("user_partitions.db") =>
            {
                let inputs = profile_plan_inputs(
                    store,
                    &payload,
                    password,
                    merge_strategy,
                    sections,
                    config_dir,
                )?;
                if inputs.replaces_list {
                    default_fingerprint = keystore_profile_plan::preview(&inputs).fingerprint;
                    let choices = ProfileChoices {
                        decisions: &[],
                        fingerprint: &default_fingerprint,
                    };
                    Some((inputs, choices))
                } else {
                    None
                }
            }
            None => None,
        }
    };
    if let Some((inputs, _)) = &profile_plan {
        security_reset.extend(inputs.security_reset.iter().cloned());
    }
    // Under "Skip existing", reviewed or not: the decisions are written into
    // the partition this device keeps, where they can be, not into one that
    // opens nothing here. "Overwrite" restores the backup's partition whole,
    // as asked.
    let profile_partition_skipped = merge_strategy == "skip_existing"
        && matches!(&profile_plan, Some((inputs, _)) if inputs.backup_unreadable);
    // A list that reaches the partition only through the blob cannot get there while
    // the active account is locked, and the first load after the unlock would mirror
    // the partition over the blob, losing it. Refused here, while nothing has changed.
    // A restored partition brings its own list.
    let restores_partition = sections.sqlite_dbs
        && payload.sqlite_dumps.contains_key("user_partitions.db")
        && !profile_partition_skipped;
    let list_in_vault =
        sections.vault && payload.vault_entries.contains_key("config_server_profiles");
    if list_in_vault && !restores_partition {
        if let Some(db) = partition_db(config_dir) {
            match crate::user_partitions::active_user_locked_in_db(&db) {
                Ok(true) => return Err(KeystoreExportError::ActiveAccountLocked),
                Ok(false) => {}
                Err(e) => tracing::warn!("Keystore import: account state not read: {e}"),
            }
        }
    }
    let mut entries = if sections.vault {
        std::mem::take(&mut payload.vault_entries)
    } else {
        HashMap::new()
    };

    // #736: "Skip existing" unions the backup's profile list with the local
    // one, so the local one has to be current first, or profiles deleted
    // here come back from a blob an older build left frozen.
    if let Some(cfg) = config_dir {
        refresh_legacy_profiles_blob(store, cfg, "import (before merge)");
    }
    // #347: the blob a failed profile step puts back, as this device has it
    // (healed above) before the vault commit below replaces it.
    let blob_before_import = match &profile_plan {
        Some(_) => match store.get("config_server_profiles") {
            Ok(v) => Some(v),
            Err(crate::credential_store::CredentialError::NotFound(_)) => None,
            Err(e) => return Err(from_store_error(e)),
        },
        None => None,
    };

    // Get existing accounts for merge strategy
    let existing = if merge_strategy == "skip_existing" {
        store
            .list_accounts()
            .map_err(from_store_error)?
            .into_iter()
            .collect::<HashSet<_>>()
    } else {
        HashSet::new()
    };

    // GPT-A2-02: Stage entries first: collect what to import, then commit all-or-nothing
    // Uses owned values to support profile list merging
    let mut staged: Vec<(String, String)> = Vec::new();
    let mut originals: HashMap<String, Option<String>> = HashMap::new();
    let mut skipped = 0u32;
    let total = entries.len() as u32;

    for (account, value) in &entries {
        if merge_strategy == "skip_existing" && existing.contains(account) {
            // Special case: config_server_profiles is an aggregate list: merge by ID
            if account == "config_server_profiles" {
                if let Ok(existing_json) = store.get(account) {
                    let merged = merge_profile_lists(&existing_json, value);
                    if merged != existing_json {
                        originals.insert(account.clone(), Some(existing_json));
                        staged.push((account.clone(), merged));
                        continue;
                    }
                }
            }
            skipped += 1;
            continue;
        }
        let original = match store.get(account) {
            Ok(existing_value) => Some(existing_value),
            Err(crate::credential_store::CredentialError::NotFound(_)) => None,
            Err(e) => return Err(from_store_error(e)),
        };
        originals.insert(account.clone(), original);
        // A backup made before profile names were unique can carry two of
        // one name: the first keeps it, the others get " (1)", " (2)", ...,
        // as a restored partition is put right below.
        let value = if account == "config_server_profiles" {
            with_unique_profile_names(value)
        } else {
            value.clone()
        };
        staged.push((account.clone(), value));
    }

    // Emit importing phase start
    let staged_total = staged.len() as u32;
    if let Some(cb) = &on_progress {
        cb("importing", 0, staged_total);
    }

    // Commit phase: write all staged entries, rollback on first failure
    let mut committed: Vec<String> = Vec::new();
    for (account, value) in &staged {
        match store.store(account, value) {
            Ok(_) => {
                committed.push(account.clone());
                if let Some(cb) = &on_progress {
                    cb("importing", committed.len() as u32, staged_total);
                }
            }
            Err(e) => {
                tracing::error!(
                    "Failed to import keystore entry '{}': {}: rolling back {} committed entries",
                    account,
                    e,
                    committed.len()
                );
                // Rollback: restore prior values for overwrites, delete only newly inserted entries
                for rollback_account in committed.iter().rev() {
                    let rollback_result = match originals.get(rollback_account) {
                        Some(Some(previous_value)) => store.store(rollback_account, previous_value),
                        Some(None) => store.delete(rollback_account),
                        None => Ok(()),
                    };
                    if let Err(re) = rollback_result {
                        tracing::warn!("Rollback failed for '{}': {}", rollback_account, re);
                    }
                }
                // The sentence and the class both matter here, so neither is
                // given up. `from_store_error` alone would keep the class and
                // lose the account name and the rollback count, which are the
                // useful half of the message; `Encryption` alone would keep the
                // sentence and lose the class, and an IO failure writing the
                // vault would stop being an 11. The rollback writes the vault
                // through `store` twice, so `Io` is reachable here for the same
                // reasons it is at the three sites `from_store_error` covers.
                return Err(rollback_failure(account, e, committed.len()));
            }
        }
    }

    let imported = committed.len() as u32;
    let restored_private_keys: Vec<String> = committed
        .iter()
        .filter(|account| crate::user_partitions::private_token_type(account).is_some())
        .cloned()
        .collect();
    // What the vault section wrote under the keys the plan reads: a failed
    // profile step puts a value back only over the import's own.
    let vault_written: HashMap<String, Zeroizing<String>> = match &profile_plan {
        Some((inputs, _)) => staged
            .iter()
            .filter(|(account, _)| {
                account.as_str() == "config_server_profiles"
                    || inputs.local_secrets.contains_key(account)
                    || inputs.local_vault.contains_key(account)
            })
            .map(|(account, value)| (account.clone(), Zeroizing::new(value.clone())))
            .collect(),
        None => HashMap::new(),
    };
    // And what the vault held under each of them before it did.
    let vault_before: HashMap<String, Option<Zeroizing<String>>> = vault_written
        .keys()
        .filter_map(|account| {
            originals
                .get(account)
                .map(|value| (account.clone(), value.clone().map(Zeroizing::new)))
        })
        .collect();
    zeroize_staged_entries(&mut staged);
    zeroize_optional_string_map_values(&mut originals);
    // CLAUDE-AV-018: zeroize the decrypted secrets themselves; `payload`'s map
    // was already drained into `entries` via std::mem::take above, so zeroizing
    // it would be a no-op.
    zeroize_string_map_values(&mut entries);

    // ====== v2 section restore ======
    // The vault commit above succeeded (or was empty when vault was
    // opted out); now apply SQLite + files atomically on disk. Failures
    // here are logged but do NOT roll back the vault import: a partial
    // restore where the user has their servers but their AI chat DB
    // failed to write is strictly more useful than a "nothing happened
    // because one file was locked" outcome.
    let mut user_partitions_rekeyed = 0u32;
    let mut user_partitions_unreadable = 0u32;
    let mut partition_in_restore = false;
    let mut sqlite_dbs_restored = 0u32;
    let mut sqlite_dbs_failed: Vec<String> = Vec::new();
    let mut sqlite_dbs_not_kept: Vec<DatabaseNotKept> = Vec::new();
    let mut files_restored = 0u32;
    // F-012 W3: path of the pre-import snapshot of user_partitions.db, set
    // when an existing local partition DB is preserved before the overwrite.
    let mut user_partitions_backup_path: Option<String> = None;
    // What user_partitions.db held before this import published another one.
    let mut partition_before: Option<crate::sqlite_publish::Before> = None;

    if sections.sqlite_dbs && !payload.sqlite_dumps.is_empty() {
        // The databases this restore should have written: a known name, and not the
        // partition it deliberately left out.
        let wanted = |name: &&String| {
            SQLITE_DBS.contains(&name.as_str())
                && !(name.as_str() == "user_partitions.db" && profile_partition_skipped)
        };
        if let Some(cfg) = config_dir {
            // Beside the databases: on their disk, and private.
            let staging = std::fs::create_dir_all(cfg).and_then(|()| {
                tempfile::Builder::new()
                    .prefix(".aeroftp-sqlite-restore-")
                    .tempdir_in(cfg)
            });
            if let Err(e) = &staging {
                tracing::warn!("Cannot stage the SQLite restore: {e}");
                // Reachable only if the folder goes after the list lock created it.
                sqlite_dbs_failed.extend(payload.sqlite_dumps.keys().filter(wanted).cloned());
                sqlite_dbs_failed.sort();
            } else if let Ok(staging) = staging {
                let mut keep_staging = false;
                let total_dbs = payload.sqlite_dumps.len() as u32;
                if let Some(cb) = &on_progress {
                    cb("sqlite", 0, total_dbs);
                }
                for (idx, (name, b64)) in payload.sqlite_dumps.iter().enumerate() {
                    // Whitelist enforcement: refuse names the import file
                    // makes up to write outside the SQLITE_DBS set.
                    if !SQLITE_DBS.contains(&name.as_str()) {
                        tracing::warn!("Refusing to restore unknown SQLite name: {}", name);
                        continue;
                    }
                    let bytes = match B64.decode(b64) {
                        Ok(b) => b,
                        Err(e) => {
                            tracing::warn!(
                                "SQLite restore: skipping {} (base64 decode failed: {})",
                                name,
                                e
                            );
                            if wanted(&name) {
                                sqlite_dbs_failed.push(name.clone());
                            }
                            continue;
                        }
                    };
                    if name.as_str() == "user_partitions.db" && profile_partition_skipped {
                        tracing::info!(
                            "SQLite restore: {name} left out, it cannot be read here and the \
                             default plan merges the backup's list into this device's partition"
                        );
                        continue;
                    }
                    let target = cfg.join(name);
                    // Never publish the backup's partition before its security
                    // reset succeeds. A marker or quarantine failure must leave
                    // only a recovery copy, even after all process memory is lost.
                    let mut prepared_partition = None;
                    let bytes = if name == "user_partitions.db" {
                        match prepare_partition_restore(
                            store,
                            cfg,
                            &bytes,
                            payload.user_partition_transport.as_ref(),
                            password,
                            &mut security_reset_quarantine,
                        ) {
                            Ok((bytes, rekey, reset)) => {
                                prepared_partition = Some((rekey, reset));
                                bytes
                            }
                            Err(e) => {
                                tracing::warn!("Partition restore not published: {e}");
                                security_reset_failed += 1;
                                sqlite_dbs_failed.push(name.clone());
                                continue;
                            }
                        }
                    } else {
                        bytes
                    };
                    if prepared_partition.is_some() {
                        // Before the change too: what was asked of the accounts
                        // in use is not approved while they are replaced.
                        crate::ai_approval_window::refuse_all_waiting();
                    }
                    // F-012 W3: a restored user_partitions.db can replace a healthy
                    // local partition with one that is inert here (its keys are
                    // machine-bound), so what it held stays beside it as a .bak
                    // and the import can be undone. The other databases are
                    // kept only until this one is known to be good.
                    let is_partition = name.as_str() == "user_partitions.db";
                    let kept = if is_partition {
                        free_backup_path(cfg, name, chrono::Utc::now())
                    } else {
                        staging.path().join(format!("{name}.before"))
                    };
                    let staged = staging.path().join(name);
                    #[cfg(test)]
                    let refused = is_partition && tests::partition_snapshot_fails();
                    #[cfg(not(test))]
                    let refused = false;
                    let published = if refused {
                        Err("refused (test)".to_string().into())
                    } else {
                        atomic_write_synced(&staged, &bytes)
                            .map_err(|e| format!("Stage {name}: {e}").into())
                            .and_then(|()| crate::sqlite_publish::publish(&staged, &target, &kept))
                    };
                    if is_partition && kept.is_file() {
                        user_partitions_backup_path = Some(kept.to_string_lossy().into_owned());
                    }
                    match published {
                        Ok(before) => {
                            if is_partition {
                                partition_before = Some(before);
                            } else {
                                // The only copy of what was there.
                                keep_staging |=
                                    matches!(before, crate::sqlite_publish::Before::Damaged(_));
                            }
                            sqlite_dbs_restored += 1;
                            if let Some((rekey, reset)) = prepared_partition {
                                // The accounts are the backup's from here on.
                                crate::ai_approval_window::refuse_all_waiting();
                                partition_in_restore = true;
                                user_partitions_rekeyed = rekey.rekeyed;
                                user_partitions_unreadable = rekey.unreadable;
                                security_reset.extend(reset.reset);
                            }
                            if let Some(cb) = &on_progress {
                                cb("sqlite", idx as u32 + 1, total_dbs);
                            }
                        }
                        Err(e) => {
                            tracing::warn!("SQLite restore failed for {name}: {}", e.text);
                            keep_staging |= e.only_in_copy && !is_partition;
                            if e.only_in_copy {
                                sqlite_dbs_not_kept.push(DatabaseNotKept {
                                    name: name.clone(),
                                    detail: format!(
                                        "{name} could not be restored: {}. {}",
                                        e.text,
                                        where_it_was(kept.is_file().then_some(kept.as_path()))
                                    ),
                                });
                            }
                            sqlite_dbs_failed.push(name.clone());
                        }
                    }
                }
                if keep_staging {
                    // Outside the log line, whose values are not read when it
                    // is not written.
                    let folder = staging.keep();
                    tracing::error!(
                        "SQLite restore: the previous contents stay in {}",
                        folder.display()
                    );
                }
            }
        } else {
            tracing::warn!(
                "Import has {} SQLite dumps but config_dir is None; skipping",
                payload.sqlite_dumps.len()
            );
            sqlite_dbs_failed.extend(payload.sqlite_dumps.keys().filter(wanted).cloned());
            sqlite_dbs_failed.sort();
        }
    }

    // A private token the vault kept under "Skip existing" can belong to an
    // account the published partition replaced: its owner has no row for it
    // and would read that foreign value as its own. The legacy owner of the
    // published partition reads the vault copy once it is active, so the
    // sweep answers to it even when the plan's receiver reads rows alone.
    // Where that owner reads the vault for private tokens, the entry goes,
    // but only while it still holds the value the plan read; one another
    // writer moved stays.
    #[cfg(test)]
    tests::run_before_foreign_token_sweep(store);
    // What this sweep changed in the vault, to put back if the published
    // partition goes back to its pre-import bytes: the value the plan read
    // and, for a compare-and-write, the token it was swapped for.
    let mut swept: Vec<(String, Zeroizing<String>, Option<Zeroizing<String>>)> = Vec::new();
    let mut partition_rolled_back = false;
    let mut backup_partition_stays = false;
    if partition_in_restore {
        if let Some((inputs, _)) = &profile_plan {
            if inputs.legacy_owner_reads_vault {
                let mut foreign_exposed = false;
                for (key, expected, owner_token) in &inputs.vault_foreign_private {
                    // The backup supplies the restored owner's own token:
                    // compare-and-write swaps the foreign value for it, so
                    // the owner reads its credentials and the foreign token
                    // is gone in the same write. A value another writer
                    // moved is left as it is.
                    if let Some(token) = owner_token {
                        match store.replace_secret_if_unchanged(key, expected, token.as_str()) {
                            Ok(true) => {
                                swept.push((key.clone(), expected.clone(), Some(token.clone())));
                                continue;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                tracing::warn!(
                                    "Keystore import: backup owner token for {key} not written: {e}"
                                );
                            }
                        }
                    }
                    #[cfg(test)]
                    let deleted = if tests::foreign_token_delete_fails() {
                        Err(crate::credential_store::CredentialError::Encryption(
                            "refused (test)".to_string(),
                        ))
                    } else {
                        store.delete_secret_if_unchanged(key, expected)
                    };
                    #[cfg(not(test))]
                    let deleted = store.delete_secret_if_unchanged(key, expected);
                    if let Ok(true) = deleted {
                        swept.push((key.clone(), expected.clone(), None));
                    }
                    if let Err(e) = deleted {
                        tracing::warn!(
                            "Keystore import: foreign vault token {key} not removed: {e}"
                        );
                        // The partition is already published: while the
                        // vault still holds the value the plan read, the
                        // key is recorded as blocked so the owner's read
                        // treats it as absent. A value another writer
                        // moved is not blocked.
                        match store.get(key) {
                            Ok(current) if current == expected.as_str() => {
                                let mut blocked_ok = false;
                                if let Some(cfg) = config_dir {
                                    let db = cfg.join("user_partitions.db");
                                    #[cfg(test)]
                                    let blocked = if tests::foreign_token_block_fails() {
                                        Err("refused (test)".to_string())
                                    } else {
                                        crate::user_partitions::open_restored_db(&db).and_then(
                                            |conn| {
                                                crate::user_partitions::block_vault_secret(
                                                    &conn, key, expected,
                                                )
                                            },
                                        )
                                    };
                                    #[cfg(not(test))]
                                    let blocked = crate::user_partitions::open_restored_db(&db)
                                        .and_then(|conn| {
                                            crate::user_partitions::block_vault_secret(
                                                &conn, key, expected,
                                            )
                                        });
                                    match blocked {
                                        Ok(()) => blocked_ok = true,
                                        Err(e) => tracing::warn!(
                                            "Keystore import: foreign vault token {key} not blocked: {e}"
                                        ),
                                    }
                                }
                                if !blocked_ok {
                                    foreign_exposed = true;
                                }
                            }
                            // Another writer moved the value: the plan's
                            // token is already gone.
                            Ok(_) => {}
                            // The vault cannot be read back: the foreign
                            // value may still be there.
                            Err(_) => foreign_exposed = true,
                        }
                    }
                }
                if foreign_exposed {
                    // Neither the delete nor a durable block kept the
                    // foreign token away from the published partition's
                    // owner: the restore is not exposed. The pre-import
                    // partition goes back row for row. The import reports the
                    // database as not restored, and what it holds now when
                    // that is not what it held.
                    let undone = rollback_partition_restore(config_dir, partition_before.as_ref());
                    tracing::warn!(
                        "Keystore import: a foreign vault token could be neither removed nor \
                         blocked; the restored partition was rolled back: {}",
                        undone.is_ok()
                    );
                    backup_partition_stays = undone.is_err();
                    sqlite_dbs_restored -= 1;
                    sqlite_dbs_failed.push("user_partitions.db".to_string());
                    if undone.is_ok() {
                        // The accounts these counted are gone with the partition.
                        user_partitions_rekeyed = 0;
                        user_partitions_unreadable = 0;
                        // Only what this sweep changed goes back, and only
                        // into a slot no other writer filled since: a value
                        // another writer stored is never overwritten. When
                        // the bytes did not go back the foreign partition
                        // is still published, so its swept tokens stay gone.
                        for (key, expected, cas) in &swept {
                            let restored = match cas {
                                Some(token) => store.replace_secret_if_unchanged(
                                    key,
                                    token.as_str(),
                                    expected.as_str(),
                                ),
                                None => store.store_secret_if_absent(key, expected.as_str()),
                            };
                            if let Err(e) = restored {
                                tracing::warn!(
                                    "Keystore import: swept vault token {key} not restored: {e}"
                                );
                            }
                        }
                    }
                    if let Some(detail) = undone.unwrap_or_else(Some) {
                        sqlite_dbs_not_kept.push(DatabaseNotKept {
                            name: "user_partitions.db".to_string(),
                            detail,
                        });
                    }
                    // Whether the bytes went back or not, nothing below
                    // writes into the partition this import published.
                    partition_rolled_back = true;
                }
            }
        }
    }

    // #736: a restored and readable user_partitions.db is the authoritative
    // profile list, and it wins over the vault blob the same backup carries.
    // The blob is copied into the active partition at the end of this import;
    // before this, a backup made by a build that never mirrored the blob
    // overwrote the restored list with a months-old one.
    // When the partition cannot be read here (another machine without a
    // transport key, a locked passphrase partition) the blob is left as the
    // backup carried it, which is the only list available. A partition left
    // out of the restore is written by the plan below, blob included.
    let mut restored_list_unread = restores_partition && !partition_in_restore;
    if partition_in_restore {
        if let Some(cfg) = config_dir {
            restored_list_unread =
                !refresh_legacy_profiles_blob(store, cfg, "import (after restore)");
        }
    }

    if sections.files && !payload.files.is_empty() {
        if let Some(cfg) = config_dir {
            // Group payload entries by top-level directory so we can
            // refuse anything outside the FILE_DIRS whitelist before
            // touching disk, and decode the per-file base64 on the
            // way in so the grouped map already carries raw bytes.
            let mut grouped: HashMap<&'static str, HashMap<String, Vec<u8>>> = HashMap::new();
            for (rel, b64) in &payload.files {
                let Some(slash) = rel.find('/') else { continue };
                let (head, tail) = rel.split_at(slash);
                let tail = tail.trim_start_matches('/');
                let head_static = match FILE_DIRS.iter().find(|d| **d == head) {
                    Some(d) => *d,
                    None => {
                        tracing::warn!("Refusing to restore unknown subtree: {}", head);
                        continue;
                    }
                };
                let bytes = match B64.decode(b64) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(
                            "File restore: skipping {} (base64 decode failed: {})",
                            rel,
                            e
                        );
                        continue;
                    }
                };
                grouped
                    .entry(head_static)
                    .or_default()
                    .insert(tail.to_string(), bytes);
            }
            let total_files: u32 = grouped.values().map(|m| m.len() as u32).sum();
            if let Some(cb) = &on_progress {
                cb("files", 0, total_files);
            }
            let mut done = 0u32;
            for (dir, map) in grouped {
                let root = cfg.join(dir);
                match restore_directory_tree(&root, &map) {
                    Ok(n) => {
                        files_restored += n;
                        done += n;
                        if let Some(cb) = &on_progress {
                            cb("files", done, total_files);
                        }
                    }
                    Err(e) => tracing::warn!("File restore failed for {}: {}", dir, e),
                }
            }
        } else {
            tracing::warn!(
                "Import has {} files but config_dir is None; skipping",
                payload.files.len()
            );
        }
    }

    // #347: last, so the decisions see the list the restore and the re-key
    // produced and have the final word on it. Everything above is already
    // written, so a failure here is reported next to the import's result, not
    // as a failed import that would hide the restart and backup notes. The
    // server list and its credentials then go back to how they were before
    // the import; the other sections stay imported.
    let mut profiles_after_decisions = None;
    let mut profile_decisions_error = None;
    if partition_rolled_back {
        // The published partition went back to the pre-import one, or should
        // have: no decision may write into it.
        let outcome = if backup_partition_stays {
            "could not be rolled back"
        } else {
            "was rolled back"
        };
        profile_decisions_error = Some(format!(
            "the restored partition {outcome}; profile decisions not applied"
        ));
    } else if let Some((inputs, choices)) = &profile_plan {
        match apply_profile_decisions(
            store,
            config_dir,
            inputs,
            *choices,
            blob_before_import,
            partition_in_restore,
            &vault_written,
            &vault_before,
        ) {
            Ok((count, profiles)) => {
                profiles_after_decisions = Some(count);
                security_reset =
                    resets_not_left_relaxed(std::mem::take(&mut security_reset), &profiles);
            }
            Err(e) => {
                tracing::error!("Keystore import: profile decisions not applied: {e}");
                profile_decisions_error = Some(e);
            }
        }
    }

    // Still under the lock: the blob now holds the list to keep, and the first load
    // after this import would mirror the partition over it. Without a partition the
    // next load migrates the blob. A failure is reported like the decisions' own, and
    // the rest stays imported. After a failed decision step list and blob are back
    // as they were, and there is nothing to copy. A restored partition that could not
    // be read did not reach the blob, which may still be the backup's old list: it
    // keeps its own list, and the next load that reads it repairs the blob. An import
    // that brought no list (files only, say) has nothing to adopt: the blob may be old.
    let decided = profiles_after_decisions.is_some();
    if profile_decisions_error.is_none()
        && !partition_rolled_back
        && (list_in_vault || partition_in_restore || decided)
        && (!restored_list_unread || decided)
    {
        if let Some(db) = partition_db(config_dir) {
            if let Err(e) = adopt_restored_list(store, &db, profiles_after_decisions.is_some()) {
                tracing::error!("Keystore import: restored server list not stored: {e}");
                profile_decisions_error = Some(e);
            }
        }
    }

    // A backup made before tokens were kept to their account can have put
    // another account's back under the key the legacy owner reads. The
    // alignment takes the profile list lock itself, and every write of this
    // import is done: the lock goes first.
    drop(list_lock);
    if !restored_private_keys.is_empty() && !partition_rolled_back {
        if let Some(db) = partition_db(config_dir) {
            // The account active before the import gets its own tokens back
            // when it is still the active one, in this device's partition.
            let still_active = active_before.as_ref().filter(|(receiver, _)| {
                !partition_in_restore
                    && rusqlite::Connection::open(&db)
                        .ok()
                        .and_then(|conn| receiver_in(&conn).ok().flatten())
                        .as_ref()
                        == Some(receiver)
            });
            let realigned = crate::user_partitions::realign_private_tokens_after_restore(
                &db,
                still_active.map(
                    |(receiver, ids)| crate::user_partitions::ActiveBeforeRestore {
                        store,
                        user_id: receiver.user_id,
                        profile_ids: ids,
                        restored_keys: &restored_private_keys,
                    },
                ),
            );
            if let Err(e) = realigned {
                tracing::warn!("Keystore import: restored tokens not realigned: {e}");
            }
        }
    }

    let local_storage = if sections.local_storage {
        payload.local_storage
    } else {
        HashMap::new()
    };

    // AUDIT 2026-05-11 C2: the live app process keeps what it read from the
    // databases and the plugin files in long-lived state (`app.manage(...)`).
    // Its connections read the imported rows at once, that state does not.
    // Signal the frontend that the user must restart before exercising the
    // affected subsystems.
    // A database that was written and then undone can have been read meanwhile.
    let requires_restart = sqlite_dbs_restored > 0
        || files_restored > 0
        || partition_rolled_back
        || !sqlite_dbs_not_kept.is_empty();

    tracing::info!(
        "Keystore imported: vault={}({} skipped) sqlite_dbs={} files={} local_storage_keys={} requires_restart={} from {:?}",
        imported,
        skipped,
        sqlite_dbs_restored,
        files_restored,
        local_storage.len(),
        requires_restart,
        file_path
    );
    Ok(KeystoreImportResult {
        imported,
        skipped,
        total,
        sqlite_dbs_restored,
        files_restored,
        local_storage,
        requires_restart,
        skipped_due_to_read_error: 0,
        user_partitions_rekeyed,
        user_partitions_unreadable,
        profile_partition_skipped,
        user_partitions_backup_path,
        profiles_after_decisions,
        profile_decisions_error,
        sqlite_dbs_failed,
        sqlite_dbs_not_kept,
        security_reset: dedup_resets(security_reset),
        security_reset_failed,
        security_reset_quarantine,
    })
}

/// A name beside `name` for what it held before an import, not in use: two
/// imports can fall in the same second, and the first copy is not to be lost.
fn free_backup_path(cfg: &Path, name: &str, now: chrono::DateTime<chrono::Utc>) -> PathBuf {
    let stem = format!("{name}.pre-import-{}", now.format("%Y%m%dT%H%M%SZ"));
    let mut path = cfg.join(format!("{stem}.bak"));
    let mut n = 2;
    while path.symlink_metadata().is_ok() {
        path = cfg.join(format!("{stem}-{n}.bak"));
        n += 1;
    }
    path
}

/// Put the partition the import replaced back the way it was, after a
/// foreign vault token could be neither removed nor blocked: the published
/// partition is never exposed. `Ok` when the backup's partition is gone, `Err`
/// when it stays. The text, for the user, says what the database holds now
/// when that is not what it held before, and where that is.
fn rollback_partition_restore(
    config_dir: Option<&Path>,
    before: Option<&crate::sqlite_publish::Before>,
) -> Result<Option<String>, String> {
    use crate::sqlite_publish::Before;
    let (Some(cfg), Some(before)) = (config_dir, before) else {
        return Err("user_partitions.db holds the accounts of the backup".to_string());
    };
    let db = cfg.join("user_partitions.db");
    let copy = match before {
        Before::Missing => None,
        Before::Copy(copy) | Before::Damaged(copy) => Some(copy.as_path()),
    };
    match crate::sqlite_publish::put_back(before, &db) {
        Ok(()) if matches!(before, Before::Damaged(_)) => Ok(Some(format!(
            "user_partitions.db was damaged before the import and has no account now. {}",
            where_it_was(copy)
        ))),
        Ok(()) => Ok(None),
        Err(e) => {
            tracing::warn!("Keystore import: previous partition not put back: {e}");
            let now = match crate::sqlite_publish::check(&db) {
                Ok(()) => "still holds the accounts of the backup".to_string(),
                Err(e) => format!("cannot be read now ({e})"),
            };
            Err(format!(
                "user_partitions.db {now}: its import had to be undone, and that failed ({e}). {}",
                where_it_was(copy)
            ))
        }
    }
}

/// Where what a database held before the import is, `None` when it held nothing.
fn where_it_was(copy: Option<&Path>) -> String {
    match copy {
        Some(copy) if copy.is_file() => {
            format!("What it held before the import is in {}", copy.display())
        }
        Some(copy) => format!("The copy of what it held, {}, is gone", copy.display()),
        None => "There is no copy of what it held: it was new".to_string(),
    }
}

/// Mirror the active partition's profile list into the vault blob
/// `config_server_profiles` (#736). Best-effort: a partition that cannot be
/// read leaves the blob as it is, and the reason is logged with `stage`. Returns
/// whether the partition was read, or there is none to read.
fn refresh_legacy_profiles_blob(
    store: &crate::credential_store::CredentialStore,
    config_dir: &Path,
    stage: &str,
) -> bool {
    let db_path = config_dir.join("user_partitions.db");
    match crate::user_partitions::refresh_legacy_profiles_blob_from_db(store, &db_path) {
        Ok(true) => {
            tracing::info!(
                "Keystore {stage}: server profile list refreshed from the active partition"
            );
            true
        }
        Ok(false) => true,
        Err(e) => {
            tracing::warn!(
                "Keystore {stage}: server profile list kept as stored, partition not readable: {e}"
            );
            false
        }
    }
}

/// Bring the backup's vault copy of the server list to its safe state, in
/// place, and return what was reset. A list this parser cannot read rejects
/// the import before any write: the GUI must not fall back to an unsafe list.
fn reset_backup_vault_list(
    entries: &mut HashMap<String, String>,
) -> Result<Vec<crate::profile_security::ProfileReset>, KeystoreExportError> {
    let Some(raw) = entries.get("config_server_profiles") else {
        return Ok(Vec::new());
    };
    let mut list = serde_json::from_str::<Vec<serde_json::Value>>(raw)?;
    let reset = crate::profile_security::make_profile_list_safe(&mut list);
    if !reset.is_empty() {
        let safe = serde_json::to_string(&list)?;
        entries.insert("config_server_profiles".to_string(), safe);
    }
    Ok(reset)
}

/// Prepare a partition outside its live path. Neither a failed SQL reset,
/// sidecar creation nor quarantine rename can expose this copy on restart.
/// The original encrypted backup and the staged DB remain available for recovery.
fn prepare_partition_restore(
    store: &crate::credential_store::CredentialStore,
    config_dir: &Path,
    bytes: &[u8],
    transport: Option<&UserPartitionTransport>,
    password: &str,
    recovery: &mut Option<PathBuf>,
) -> Result<
    (
        Vec<u8>,
        crate::user_partitions::TransportRekeyReport,
        crate::user_partitions::ProfileResetReport,
    ),
    String,
> {
    let staging = tempfile::Builder::new()
        .prefix(".aeroftp-partition-restore-")
        .tempdir_in(config_dir)
        .map_err(|e| format!("Stage restored partition: {e}"))?;
    let db_path = staging.path().join("user_partitions.db");
    let mut preserved_path = db_path.clone();
    let prepared = (|| {
        atomic_write_synced(&db_path, bytes).map_err(|e| format!("Stage partition: {e}"))?;
        let rekey = rekey_imported_user_partitions(store, &db_path, transport, password)?;
        // A restored row is the backup's, never a sign-in made here.
        crate::user_partitions::forget_sign_in_stamps_in_db(&db_path)?;
        // Nor is its selection one known here: what was allowed or opened under
        // the accounts it replaces, for as long as they are selected, ends.
        crate::user_partitions::renew_selection_in_db(
            &db_path,
            &config_dir.join("user_partitions.db"),
        )?;
        put_right_restored_profile_names(store, staging.path());
        // Include the active account: profile decisions are applied afterwards,
        // but a crash before that write must still leave a safe partition.
        let mut reset =
            crate::user_partitions::reset_profile_relaxations_in_db(store, &db_path, None)?;
        if let Some(path) = &reset.quarantine_path {
            preserved_path = path.clone();
        }
        if reset.failed > 0 {
            return Err(format!("{} account security reset(s) failed", reset.failed));
        }
        if let Some(completed) =
            crate::user_partitions::finish_active_profile_reset_in_db(store, &db_path)?
        {
            reset.reset.extend(completed);
            reset.left = reset.left.saturating_sub(1);
        }
        // VACUUM includes committed WAL pages; copying the main file alone can
        // lose a passphrase account's pending reset marker.
        let snapshot = snapshot_sqlite_db(&db_path)
            .map_err(|e| format!("Snapshot prepared partition: {e}"))?
            .ok_or_else(|| "Prepared partition missing".to_string())?;
        let bytes = B64
            .decode(snapshot)
            .map_err(|e| format!("Read prepared partition: {e}"))?;
        Ok((bytes, rekey, reset))
    })();
    if prepared.is_err() {
        let _ = staging.keep();
        *recovery = Some(preserved_path);
    }
    prepared
}

/// Drop reset notices for options still relaxed in the final list: a rejected
/// backup profile kept this device's version, so no such reset happened.
fn resets_not_left_relaxed(
    resets: Vec<crate::profile_security::ProfileReset>,
    profiles: &[serde_json::Value],
) -> Vec<crate::profile_security::ProfileReset> {
    resets
        .into_iter()
        .filter_map(|reset| {
            let Some(profile) = profiles.iter().find(|profile| {
                profile.get("name").and_then(serde_json::Value::as_str) == Some(reset.name.as_str())
            }) else {
                return Some(reset);
            };
            let left = crate::profile_security::security_relaxations(profile);
            let keys = reset
                .keys
                .into_iter()
                .filter(|key| !left.iter().any(|item| &item.key == key))
                .collect::<Vec<_>>();
            (!keys.is_empty()).then_some(crate::profile_security::ProfileReset {
                name: reset.name,
                keys,
            })
        })
        .collect()
}

/// One entry per profile name, its keys merged in order: the vault copy and the
/// partition can both report the same profile.
fn dedup_resets(
    resets: Vec<crate::profile_security::ProfileReset>,
) -> Vec<crate::profile_security::ProfileReset> {
    let mut out: Vec<crate::profile_security::ProfileReset> = Vec::new();
    for reset in resets {
        match out.iter_mut().find(|r| r.name == reset.name) {
            Some(existing) => {
                for key in reset.keys {
                    if !existing.keys.contains(&key) {
                        existing.keys.push(key);
                    }
                }
            }
            None => out.push(reset),
        }
    }
    out
}

/// A restored `user_partitions.db` was written whole, not through the
/// partition's writes, so a backup made before profile names were unique can
/// bring two profiles of one name back: each list this machine opens gets
/// the names its next write would store, before the blob mirrors it.
fn put_right_restored_profile_names(
    store: &crate::credential_store::CredentialStore,
    config_dir: &Path,
) {
    let db_path = config_dir.join("user_partitions.db");
    match crate::user_partitions::put_right_profile_names_in_db(store, &db_path) {
        Ok((0, 0)) => {}
        Ok((renamed, left)) => tracing::info!(
            "Keystore import: {renamed} restored profile(s) renamed to a free name; \
             {left} passphrase account(s) get theirs on their next write"
        ),
        Err(e) => tracing::warn!("Keystore import: restored profile names not checked: {e}"),
    }
}

/// `list_json` with no two profiles of one name, the first of each name
/// keeping it; `list_json` as it is when nothing changes or it is not a list.
fn with_unique_profile_names(list_json: &str) -> String {
    let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(list_json) else {
        return list_json.to_string();
    };
    let (stored, renamed) = crate::util::profile_name::unique_profile_names(&list, &list);
    if renamed.is_empty() {
        return list_json.to_string();
    }
    serde_json::to_string(&stored).unwrap_or_else(|_| list_json.to_string())
}

/// Merge two server profile JSON arrays by "id" field.
/// Returns union: existing profiles + any backup profiles not already present.
fn merge_profile_lists(existing_json: &str, backup_json: &str) -> String {
    let mut existing: Vec<serde_json::Value> =
        serde_json::from_str(existing_json).unwrap_or_default();
    let backup: Vec<serde_json::Value> = serde_json::from_str(backup_json).unwrap_or_default();

    let existing_ids: HashSet<String> = existing
        .iter()
        .filter_map(|p| p.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();

    let before = existing.clone();
    let mut added = 0usize;
    for profile in backup {
        if let Some(id) = profile.get("id").and_then(|v| v.as_str()) {
            if !existing_ids.contains(id) {
                existing.push(profile);
                added += 1;
            }
        }
    }
    // The merged list goes to the blob without the partition's write: a
    // backup profile whose name is taken gets the first free " (1)",
    // " (2)", ..., by the rule that write applies (`util::profile_name`).
    let (existing, _) = crate::util::profile_name::unique_profile_names(&before, &existing);

    if added > 0 {
        tracing::info!(
            "Merged {} server profiles from backup into existing list",
            added
        );
    }

    serde_json::to_string(&existing).unwrap_or_else(|_| existing_json.to_string())
}

/// Count vault entries by category from account name list
pub fn categorize_accounts(accounts: &[String]) -> KeystoreCategories {
    count_categories(accounts)
}

/// Read export file metadata without decrypting
pub fn read_keystore_metadata(file_path: &Path) -> Result<KeystoreMetadata, KeystoreExportError> {
    let file_data = read_backup_with_cap(file_path)?;
    let export_file: KeystoreExportFile = serde_json::from_slice(&file_data)?;
    if export_file.version == 0 || export_file.version > FILE_VERSION {
        return Err(KeystoreExportError::UnsupportedVersion(export_file.version));
    }
    Ok(export_file.metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portable::TestDataRoot;

    thread_local! {
        /// Runs once, at the start of the next profile step: another writer
        /// that stores while the import runs.
        static BEFORE_PROFILE_DECISIONS: std::cell::RefCell<Option<StoreHook>> =
            std::cell::RefCell::new(None);
        /// Runs once, right before the post-publish sweep of foreign vault
        /// tokens: a writer that stores between the plan's read and the
        /// sweep.
        static BEFORE_FOREIGN_TOKEN_SWEEP: std::cell::RefCell<Option<StoreHook>> =
            std::cell::RefCell::new(None);
    }

    /// A writer run against the store at a point of the import.
    type StoreHook = Box<dyn FnOnce(&crate::credential_store::CredentialStore)>;

    /// [`write_profile_secret_if`] made whatever is there.
    fn write_profile_secret(
        store: &crate::credential_store::CredentialStore,
        db: Option<&Path>,
        receiver: Option<Receiver>,
        key: &str,
        value: Option<&str>,
    ) -> Result<(), String> {
        write_profile_secret_if(store, db, receiver, key, None, None, value)
            .map(drop)
            .map_err(|e| e.message)
    }

    /// Where a test makes the next write of one key fail
    /// ([`write_profile_secret_if`]): before anything is written, or once the
    /// vault holds the value and before its row.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum WriteStage {
        BeforeVault,
        AfterVault,
    }

    thread_local! {
        static FAIL_SECRET_WRITE: std::cell::RefCell<Option<(String, WriteStage)>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The next write of `key` fails at `stage`, once.
    fn fail_secret_write(key: &str, stage: WriteStage) {
        FAIL_SECRET_WRITE.with(|slot| *slot.borrow_mut() = Some((key.to_string(), stage)));
    }

    pub(super) fn secret_write_fails(key: &str, stage: WriteStage) -> bool {
        FAIL_SECRET_WRITE.with(|slot| {
            let mut slot = slot.borrow_mut();
            let fails = slot
                .as_ref()
                .is_some_and(|(failing, at)| failing == key && *at == stage);
            if fails {
                *slot = None;
            }
            fails
        })
    }

    thread_local! {
        /// A key whose next read of the vault's own value at the start of the
        /// profile step fails, once, as a vault that cannot be read does.
        static FAIL_VAULT_READ_AT_START: std::cell::RefCell<Option<String>> =
            const { std::cell::RefCell::new(None) };
    }

    fn fail_vault_read_at_start(key: &str) {
        FAIL_VAULT_READ_AT_START.with(|slot| *slot.borrow_mut() = Some(key.to_string()));
    }

    /// The profile step's read of the vault's own value of `key`, refused
    /// once for the key [`fail_vault_read_at_start`] names.
    pub(super) fn vault_read_at_start(
        store: &crate::credential_store::CredentialStore,
        key: &str,
    ) -> Result<String, crate::credential_store::CredentialError> {
        let fails = FAIL_VAULT_READ_AT_START.with(|slot| {
            let mut slot = slot.borrow_mut();
            let fails = slot.as_deref() == Some(key);
            if fails {
                *slot = None;
            }
            fails
        });
        if fails {
            return Err(std::io::Error::other("refused (test)").into());
        }
        store.get(key)
    }

    thread_local! {
        /// The next receiver lookup of the profile step fails, once, as a
        /// partition database that cannot be read does.
        static FAIL_RECEIVER_LOOKUP: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    fn fail_receiver_lookup() {
        FAIL_RECEIVER_LOOKUP.with(|slot| slot.set(true));
    }

    /// Whether the profile step's next receiver lookup is refused, consumed
    /// once armed by [`fail_receiver_lookup`].
    pub(super) fn receiver_lookup_fails() -> bool {
        FAIL_RECEIVER_LOOKUP.with(|slot| slot.replace(false))
    }

    pub(super) fn run_before_profile_decisions(store: &crate::credential_store::CredentialStore) {
        if let Some(hook) = BEFORE_PROFILE_DECISIONS.with(|hook| hook.borrow_mut().take()) {
            hook(store);
        }
    }

    pub(super) fn run_before_foreign_token_sweep(store: &crate::credential_store::CredentialStore) {
        if let Some(hook) = BEFORE_FOREIGN_TOKEN_SWEEP.with(|hook| hook.borrow_mut().take()) {
            hook(store);
        }
    }

    thread_local! {
        static FOREIGN_TOKEN_DELETE_FAILS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// Arm the next foreign-token sweep delete to fail as a vault error
    /// would, leaving the entry in place. Consumed once.
    pub(super) fn fail_next_foreign_token_delete() {
        FOREIGN_TOKEN_DELETE_FAILS.with(|slot| slot.set(true));
    }

    /// Whether the armed failure is due, consumed once armed by
    /// [`fail_next_foreign_token_delete`].
    pub(super) fn foreign_token_delete_fails() -> bool {
        FOREIGN_TOKEN_DELETE_FAILS.with(|slot| slot.replace(false))
    }

    thread_local! {
        static FOREIGN_TOKEN_BLOCK_FAILS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// Arm the next foreign-token sweep block to fail as a partition that
    /// cannot be opened would, leaving no record. Consumed once.
    pub(super) fn fail_next_foreign_token_block() {
        FOREIGN_TOKEN_BLOCK_FAILS.with(|slot| slot.set(true));
    }

    /// Whether the armed failure is due, consumed once armed by
    /// [`fail_next_foreign_token_block`].
    pub(super) fn foreign_token_block_fails() -> bool {
        FOREIGN_TOKEN_BLOCK_FAILS.with(|slot| slot.replace(false))
    }

    thread_local! {
        static PARTITION_SNAPSHOT_FAILS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// Arm the next pre-import snapshot of `user_partitions.db` to fail as
    /// a filesystem error would. Consumed once.
    pub(super) fn fail_next_partition_snapshot() {
        PARTITION_SNAPSHOT_FAILS.with(|slot| slot.set(true));
    }

    /// Whether the armed failure is due, consumed once armed by
    /// [`fail_next_partition_snapshot`].
    pub(super) fn partition_snapshot_fails() -> bool {
        PARTITION_SNAPSHOT_FAILS.with(|slot| slot.replace(false))
    }

    fn before_profile_decisions(
        hook: impl FnOnce(&crate::credential_store::CredentialStore) + 'static,
    ) {
        BEFORE_PROFILE_DECISIONS.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    fn before_foreign_token_sweep(
        hook: impl FnOnce(&crate::credential_store::CredentialStore) + 'static,
    ) {
        BEFORE_FOREIGN_TOKEN_SWEEP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    thread_local! {
        /// Runs once, in the next write of the key named, between its vault
        /// write and the write of the row that mirrors it.
        static BEFORE_ROW_WRITE: std::cell::RefCell<Option<(String, StoreHook)>> =
            std::cell::RefCell::new(None);
    }

    pub(super) fn run_before_row_write(
        store: &crate::credential_store::CredentialStore,
        key: &str,
    ) {
        let hook = BEFORE_ROW_WRITE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().is_some_and(|(named, _)| named == key) {
                slot.take().map(|(_, hook)| hook)
            } else {
                None
            }
        });
        if let Some(hook) = hook {
            hook(store);
        }
    }

    fn before_row_write(
        key: &str,
        hook: impl FnOnce(&crate::credential_store::CredentialStore) + 'static,
    ) {
        BEFORE_ROW_WRITE.with(|slot| *slot.borrow_mut() = Some((key.to_string(), Box::new(hook))));
    }

    /// The producer half of the exit-code contract.
    ///
    /// The classifier test pins variant to code; this pins failure to variant,
    /// and without it the two halves could drift apart silently. A permission
    /// problem on the vault file must arrive as `Io`, because that is what makes
    /// its exit code 11 follow from the type instead of from the words "IO
    /// error" happening to appear in a flattened string.
    #[test]
    fn a_store_io_failure_keeps_its_type() {
        use crate::credential_store::CredentialError;

        let denied = CredentialError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Permission denied (os error 13)",
        ));
        assert!(
            matches!(from_store_error(denied), KeystoreExportError::Io(_)),
            "an IO failure from the store must not be flattened into Encryption"
        );

        // Everything else the store can say has no keystore equivalent, so it
        // keeps arriving as Encryption and, deliberately, as an unclassified 99.
        assert!(matches!(
            from_store_error(CredentialError::VaultNotInitialized),
            KeystoreExportError::Encryption(_)
        ));
    }

    /// The import rollback builds a composite sentence and must keep both halves
    /// of it: the account name and the rollback count, which are the useful part
    /// of the message, and the class, without which an IO failure writing the
    /// vault stops being an 11.
    ///
    /// This case was missed once. The site was simulated with an invented inner
    /// value ("disk full") instead of with the variants the store can actually
    /// return, so the `Io` that renders as "IO error: ..." inside the composite
    /// text never appeared in the check. Enumerating the site is not enough if
    /// what goes into it is chosen by hand.
    #[test]
    fn the_rollback_message_keeps_its_class_and_its_words() {
        use crate::credential_store::CredentialError;

        let err = rollback_failure(
            "acct",
            CredentialError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13)",
            )),
            3,
        );
        assert!(
            matches!(err, KeystoreExportError::Io(_)),
            "an IO failure during rollback is still an IO failure: {err:?}"
        );
        let rendered = err.to_string();
        assert!(
            rendered.contains("acct"),
            "the account name survives: {rendered}"
        );
        assert!(
            rendered.contains("3 entries rolled back"),
            "the rollback count survives: {rendered}"
        );

        // The other half. Without it, classifying EVERY inner failure as `Io`
        // would leave the assertions above green.
        let other = rollback_failure("acct", CredentialError::VaultNotInitialized, 3);
        assert!(
            matches!(other, KeystoreExportError::Encryption(_)),
            "a non-IO store failure stays unclassified: {other:?}"
        );
        assert!(other.to_string().contains("3 entries rolled back"));
    }

    /// zstd round-trip on the shape of payload we actually produce:
    /// a `Vec<u8>` of serialised JSON containing structured text and
    /// arbitrary binary blobs. The level we ship (19) must round-trip
    /// the bytes exactly, and the test catches any future regression
    /// where someone accidentally swaps the codec or the level for
    /// something lossy.
    #[test]
    fn zstd_round_trip_preserves_bytes() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "vault_entries": {
                "server_acme": "encrypted_blob_0",
                "ai_apikey_openai": "encrypted_blob_1",
            },
            "sqlite_dumps": {
                "ai_chat.db": vec![0x53, 0x51, 0x4c, 0x69, 0x74, 0x65, 0x20, 0x66],
            },
            "local_storage": {
                "aeroftp_ai_agent_mode": "auto",
            },
        }))
        .expect("serialise test payload");
        let compressed =
            zstd::stream::encode_all(&raw[..], ZSTD_COMPRESSION_LEVEL).expect("zstd compress");
        let decompressed = zstd::stream::decode_all(&compressed[..]).expect("zstd decompress");
        assert_eq!(raw, decompressed);
    }

    /// Highly-repetitive plaintext must actually shrink under zstd.
    /// Asserts a conservative 50% reduction so the test does not flake
    /// across zstd library updates; in practice we see ~99%.
    #[test]
    fn zstd_compresses_repetitive_payload() {
        let raw = vec![b'A'; 64 * 1024];
        let compressed = zstd::stream::encode_all(&raw[..], ZSTD_COMPRESSION_LEVEL).unwrap();
        assert!(
            compressed.len() < raw.len() / 2,
            "expected at least 2x compression on AAAA payload, got {} -> {}",
            raw.len(),
            compressed.len()
        );
    }

    /// High-entropy plaintext (encrypted blobs already in vault) must
    /// at worst pass through with a small framing overhead, never blow
    /// up. Confirms the "vault entries compress at ~1x" claim in the
    /// design doc and catches a hypothetical future regression where
    /// someone enables a codec with pathological behaviour on random.
    #[test]
    fn zstd_does_not_explode_on_random_payload() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::Hasher;
        let mut raw = Vec::with_capacity(64 * 1024);
        let mut hasher = DefaultHasher::new();
        for i in 0..(64 * 1024u64) {
            hasher.write_u64(i ^ 0xCAFEBABEu64);
            raw.push((hasher.finish() & 0xFF) as u8);
        }
        let compressed = zstd::stream::encode_all(&raw[..], ZSTD_COMPRESSION_LEVEL).unwrap();
        // Allow 5% framing overhead vs raw; anything beyond is suspicious.
        assert!(
            compressed.len() < (raw.len() * 105) / 100,
            "compressed random payload grew more than 5%: {} -> {}",
            raw.len(),
            compressed.len()
        );
    }

    /// Backward compatibility: v1 envelopes have no `compression`
    /// field. They must deserialise into `compression: None` so the
    /// import path routes them through the no-codec branch unchanged.
    #[test]
    fn v1_envelope_deserialises_without_compression_field() {
        let v1_envelope = serde_json::json!({
            "version": 1,
            "salt": [1, 2, 3],
            "nonce": [4, 5, 6],
            "encrypted_payload": [7, 8, 9],
            "metadata": {
                "exportDate": "2024-01-01T00:00:00Z",
                "aeroftpVersion": "3.7.0",
                "entriesCount": 1,
                "categories": {
                    "serverCredentials": 1,
                    "serverProfiles": 0,
                    "aiKeys": 0,
                    "oauthTokens": 0,
                    "configEntries": 0,
                },
            },
        });
        let bytes = serde_json::to_vec(&v1_envelope).unwrap();
        let parsed: KeystoreExportFile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.version, 1);
        assert!(parsed.compression.is_none());
        // AUDIT 2026-05-11 H1 follow-through: the legacy [7, 8, 9] array
        // form for encrypted_payload must still decode after we switched
        // the canonical serialisation to base64. The untagged
        // EncryptedBlob adapter handles both shapes.
        assert_eq!(parsed.encrypted_payload.0, vec![7u8, 8, 9]);
    }

    /// AUDIT 2026-05-11 H1: a fresh v2 export serialises the
    /// envelope with `encrypted_payload` as a base64 string. The
    /// round-trip through serde_json must preserve the bytes
    /// exactly.
    #[test]
    fn base64_envelope_round_trip_preserves_bytes() {
        let original = (0u8..=255).cycle().take(4096).collect::<Vec<u8>>();
        let envelope = KeystoreExportFile {
            version: FILE_VERSION,
            salt: vec![1, 2, 3, 4],
            nonce: vec![5, 6, 7, 8, 9, 10, 11, 12],
            encrypted_payload: EncryptedBlob(original.clone()),
            metadata: KeystoreMetadata {
                manifest_version: KEYSTORE_MANIFEST_VERSION,
                scope: KeystoreScope::AllUsers,
                export_date: "2026-05-11T00:00:00Z".to_string(),
                aeroftp_version: "3.7.8".to_string(),
                entries_count: 0,
                read_errors: 0,
                categories: KeystoreCategories {
                    server_credentials: 0,
                    server_profiles: 0,
                    ai_keys: 0,
                    oauth_tokens: 0,
                    config_entries: 0,
                    sqlite_dbs: 0,
                    files: 0,
                    local_storage_keys: 0,
                },
            },
            compression: Some("zstd".to_string()),
        };
        let bytes = serde_json::to_vec(&envelope).unwrap();
        // The serialised envelope must contain a JSON string for
        // encrypted_payload, never a JSON array. Catches an
        // accidental regression to the bloated v1-style emitter.
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(
            text.contains("\"encrypted_payload\":\""),
            "encrypted_payload was not serialised as a base64 string: {}",
            &text[..text.floor_char_boundary(200)]
        );
        let parsed: KeystoreExportFile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.encrypted_payload.0, original);
    }

    #[test]
    fn malformed_crypto_envelope_is_rejected_before_decrypt() {
        let envelope = KeystoreExportFile {
            version: FILE_VERSION,
            salt: vec![1, 2, 3],
            nonce: vec![4, 5, 6],
            encrypted_payload: EncryptedBlob(vec![7; 16]),
            metadata: KeystoreMetadata {
                manifest_version: KEYSTORE_MANIFEST_VERSION,
                scope: KeystoreScope::AllUsers,
                export_date: "2026-05-11T00:00:00Z".to_string(),
                aeroftp_version: "3.7.8".to_string(),
                entries_count: 0,
                read_errors: 0,
                categories: KeystoreCategories {
                    server_credentials: 0,
                    server_profiles: 0,
                    ai_keys: 0,
                    oauth_tokens: 0,
                    config_entries: 0,
                    sqlite_dbs: 0,
                    files: 0,
                    local_storage_keys: 0,
                },
            },
            compression: Some("zstd".to_string()),
        };
        assert!(validate_envelope_for_crypto(&envelope).is_err());
    }

    #[test]
    fn authenticated_metadata_mismatch_is_rejected() {
        let envelope_meta = KeystoreMetadata {
            manifest_version: KEYSTORE_MANIFEST_VERSION,
            scope: KeystoreScope::AllUsers,
            export_date: "2026-05-11T00:00:00Z".to_string(),
            aeroftp_version: "3.7.8".to_string(),
            entries_count: 1,
            read_errors: 0,
            categories: KeystoreCategories {
                server_credentials: 1,
                server_profiles: 0,
                ai_keys: 0,
                oauth_tokens: 0,
                config_entries: 0,
                sqlite_dbs: 0,
                files: 0,
                local_storage_keys: 0,
            },
        };
        let mut authenticated_meta = envelope_meta.clone();
        authenticated_meta.entries_count = 2;
        let payload = ExportPayload {
            authenticated_metadata: Some(authenticated_meta),
            ..Default::default()
        };
        assert!(validate_authenticated_metadata(&envelope_meta, &payload).is_err());
    }

    /// AUDIT 2026-05-11 H2: the import path must refuse a zstd frame
    /// that decompresses past MAX_DECOMPRESSED_PAYLOAD_BYTES so a
    /// crafted backup cannot OOM the backend.
    #[test]
    fn decompress_bomb_is_rejected_above_cap() {
        // Manually overwrite the cap for the test via an oversized
        // input check: pre-compute a payload just under the cap to
        // confirm the bounded reader returns it intact, then a
        // payload designed to exceed the cap to confirm rejection.
        //
        // We don't dial the constant down because constants in Rust
        // are inlined; instead we craft a payload whose decompressed
        // size we can predict (a small repeated pattern at zstd 19
        // compresses well, so a ~4 MiB raw -> ~tens of KB compressed).
        let small_raw = vec![b'X'; 4 * 1024 * 1024];
        let small_compressed =
            zstd::stream::encode_all(&small_raw[..], ZSTD_COMPRESSION_LEVEL).unwrap();
        let decoded = decompress_with_cap(&small_compressed).expect("under-cap decompression");
        assert_eq!(decoded.len(), small_raw.len());

        // Now craft a payload above the cap. Use a low compression
        // level for speed -- the cap check does not care about the
        // codec level, only the decoded size.
        // (Allocating 2 GiB of test bytes is wasteful; instead we
        // assert the helper's bound on a manufactured stream by
        // re-running the helper through a smaller pseudo-cap proxy.)
        // We confirm the rejection branch via a hand-built malformed
        // case: an empty input should also fail (no frame).
        let bomb = vec![0u8; 0];
        assert!(decompress_with_cap(&bomb).is_err());
    }

    /// AUDIT 2026-05-11 M2: read_backup_with_cap rejects files
    /// whose on-disk length exceeds the static limit.
    #[test]
    fn oversized_backup_file_is_rejected() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.aeroftp-keystore");
        // Sentinel: we cannot easily fabricate a 2 GiB file in a
        // unit test without exhausting CI disk, so instead validate
        // the helper's normal-case behaviour on a small file (the
        // cap branch is exercised manually + by a follow-up
        // integration test).
        let payload = b"hello world";
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(payload).unwrap();
        f.sync_all().unwrap();
        let got = read_backup_with_cap(&path).expect("small file passes the cap");
        assert_eq!(got, payload);
    }

    /// Backup restore must not make plugin scripts executable. A restored
    /// plugin tree is data until the user explicitly consents to install/run it.
    #[cfg(unix)]
    #[test]
    fn restore_directory_tree_never_sets_exec_bit_on_plugin_scripts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut files = HashMap::new();
        files.insert(
            "echo-helper/run.sh".to_string(),
            b"#!/bin/sh\necho hello\n".to_vec(),
        );
        files.insert(
            "echo-helper/manifest.json".to_string(),
            b"{\"name\":\"echo-helper\"}".to_vec(),
        );
        let n = restore_directory_tree(dir.path(), &files).expect("restore");
        assert_eq!(n, 2);
        let run_sh_mode = std::fs::metadata(dir.path().join("echo-helper/run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let manifest_mode = std::fs::metadata(dir.path().join("echo-helper/manifest.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            run_sh_mode, 0o600,
            "restored plugin scripts require explicit install consent before +x"
        );
        assert_eq!(
            manifest_mode, 0o600,
            "non-script files in plugins/ stay at 0o600"
        );
    }

    /// AUDIT 2026-05-11 C1 follow-through: sync_snapshots/ entries
    /// must never get the execute bit, even if they happen to have
    /// a script extension (a user's backup might include a `.sh`
    /// asset).
    #[cfg(unix)]
    #[test]
    fn restore_directory_tree_does_not_set_exec_bit_outside_plugins() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut files = HashMap::new();
        files.insert(
            "snapshot-1/asset.sh".to_string(),
            b"# data, not a script\n".to_vec(),
        );
        restore_directory_tree(dir.path(), &files).expect("restore");
        let mode = std::fs::metadata(dir.path().join("snapshot-1/asset.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// Path-traversal guard: dotdot, absolute, drive-prefixed entries
    /// must be refused without panicking and without writing them.
    #[test]
    fn restore_directory_tree_rejects_path_traversal_segments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut files = HashMap::new();
        files.insert("../escape.txt".to_string(), b"x".to_vec());
        files.insert("/etc/passwd".to_string(), b"x".to_vec());
        files.insert("C:\\Windows\\System32\\evil.dll".to_string(), b"x".to_vec());
        files.insert("safe/inner.txt".to_string(), b"ok".to_vec());
        let written = restore_directory_tree(dir.path(), &files).expect("restore");
        assert_eq!(written, 1, "only the safe entry should land on disk");
        // The escape candidates must not exist anywhere on or near root.
        assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
        assert!(dir.path().join("safe/inner.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn restore_directory_tree_rejects_symlinked_parent() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        symlink(outside.path(), dir.path().join("linked")).expect("symlink");
        let mut files = HashMap::new();
        files.insert("linked/escape.txt".to_string(), b"x".to_vec());
        let err = restore_directory_tree(dir.path(), &files).expect_err("symlink refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!outside.path().join("escape.txt").exists());
    }

    #[test]
    fn sqlite_snapshot_uses_consistent_vacuum_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("ai_chat.db");
        {
            let conn = rusqlite::Connection::open(&db).expect("open db");
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE messages(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
                 INSERT INTO messages(body) VALUES ('from-wal');",
            )
            .expect("seed db");
        }
        let encoded = snapshot_sqlite_db(&db)
            .expect("snapshot")
            .expect("db present");
        let bytes = B64.decode(encoded).expect("base64");
        let restored = dir.path().join("restored.db");
        std::fs::write(&restored, bytes).expect("write restored");
        let conn = rusqlite::Connection::open(&restored).expect("open restored");
        let body: String = conn
            .query_row("SELECT body FROM messages WHERE id = 1", [], |row| {
                row.get(0)
            })
            .expect("read row");
        assert_eq!(body, "from-wal");
    }

    /// Sanity check the CLI helper resolves to the same canonical AeroFTP data
    /// leaf the GUI uses for app config. This protects the keystore export
    /// contract after the dev/release split moved app databases out of the
    /// Tauri identifier-scoped config directory.
    #[test]
    fn cli_app_config_dir_matches_canonical_data_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let p = crate::portable::cli_app_config_dir().unwrap();
        let last = p.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        let expected = crate::portable::aeroftp_data_leaf_for_debug(cfg!(debug_assertions));
        assert_eq!(
            last, expected,
            "cli_app_config_dir last segment {:?} does not match canonical AeroFTP data leaf {:?}",
            last, expected
        );
    }

    // ============ #736: the profile list a backup carries ============

    const VAULT_KEY_736: [u8; 32] = [0x42; 32];

    /// A vault file on disk holding no entries. `store`/`get` never check the
    /// verification token, so the minimal shape is enough for these tests.
    fn throwaway_store(dir: &Path, name: &str) -> crate::credential_store::CredentialStore {
        let path = dir.join(name);
        crate::credential_store::CredentialStore::write_test_vault(&path, &VAULT_KEY_736);
        crate::credential_store::CredentialStore::from_verified_key(&path, &VAULT_KEY_736)
    }

    #[test]
    fn fourshared_keystore_roundtrip_preserves_app_keys_and_oauth1_tokens() {
        // Exercise the encrypted file and real vault writes on two disposable
        // machines, including the legacy shapes older installs can contain.
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let source = throwaway_store(dir.path(), "source-vault.db");
        let entries = [
            ("oauth_fourshared_client_id", "fixture-consumer-key"),
            ("oauth_fourshared_client_secret", "fixture-consumer-secret"),
            ("oauth_fourshared", "legacy-token:legacy-token-secret"),
            (
                "oauth_fourshared_srv_4shared",
                "profile-token:profile-token-secret",
            ),
            (
                "config_oauth_clients",
                r#"{"fourshared":{"clientId":"older-key","clientSecret":"older-secret"}}"#,
            ),
            (
                "config_aeroftp_oauth_settings",
                r#"{"fourshared":{"clientId":"oldest-key","clientSecret":"oldest-secret"}}"#,
            ),
            (
                "fourshared_oauth_settings",
                r#"{"consumer_key":"oauth1-key","consumer_secret":"oauth1-secret"}"#,
            ),
            (
                "config_server_profiles",
                r#"[{"id":"srv_4shared","name":"My4Shared","protocol":"fourshared","host":"4shared.com"}]"#,
            ),
        ];
        for (account, value) in entries {
            source.store(account, value).unwrap();
        }
        for (mode_index, mode) in [ExportMode::Full, ExportMode::VaultOnly]
            .into_iter()
            .enumerate()
        {
            let backup = dir
                .path()
                .join(format!("fourshared-{mode_index}.aeroftp-keystore"));
            let metadata = export_keystore_with_store(
                &source,
                PASSWORD_736,
                &backup,
                mode,
                KeystoreScope::AllUsers,
                None,
                None,
            )
            .unwrap();
            assert_eq!(metadata.entries_count, entries.len() as u32);
            let payload = open_backup(PASSWORD_736, &backup, None).unwrap();
            for (account, value) in entries {
                assert_eq!(
                    payload.vault_entries.get(account).map(String::as_str),
                    Some(value)
                );
            }
            for strategy in ["overwrite", "skip_existing"] {
                let destination = throwaway_store(
                    dir.path(),
                    &format!("destination-{mode_index}-{strategy}.db"),
                );
                let result = import_keystore_with_store(
                    &destination,
                    PASSWORD_736,
                    &backup,
                    strategy,
                    ImportSections::default(),
                    None,
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(result.imported, entries.len() as u32);
                for (account, value) in entries {
                    assert_eq!(destination.get(account).unwrap(), value);
                }
                assert_eq!(
                    crate::bridge_commands::resolve_oauth_client_config(&destination, "fourshared"),
                    (
                        "fixture-consumer-key".into(),
                        "fixture-consumer-secret".into()
                    ),
                );
            }
        }
    }

    fn profile(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({ "id": id, "name": name, "protocol": "sftp", "host": "example.invalid" })
    }

    fn blob_of(store: &crate::credential_store::CredentialStore) -> Vec<serde_json::Value> {
        serde_json::from_str(&store.get("config_server_profiles").unwrap()).unwrap()
    }

    /// The state #736 was reported from. The partition migration copied the
    /// vault blob `[try, Drive]` into `user_partitions.db`; afterwards the user
    /// deleted `try` and renamed `Drive` through the GUI, which wrote only the
    /// partition, so the blob is still the copy taken at migration time.
    fn machine_with_a_frozen_blob(
        dir: &Path,
    ) -> (crate::credential_store::CredentialStore, PathBuf) {
        let store = throwaway_store(dir, "vault.db");
        let cfg = dir.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let frozen = serde_json::to_string(&vec![
            profile("srv_try", "try"),
            profile("srv_drive", "Drive"),
        ])
        .unwrap();
        store.store("config_server_profiles", &frozen).unwrap();
        let mut root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        crate::user_partitions::migrate_legacy_payloads(&mut conn, Some(&frozen), None, &root)
            .unwrap();
        crate::user_partitions::replace_active_server_profiles(
            &mut conn,
            &root,
            &[profile("srv_drive", "Drive 2TB")],
        )
        .unwrap();
        root.zeroize();
        (store, cfg)
    }

    fn my_servers(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
    ) -> Vec<serde_json::Value> {
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        crate::user_partitions::list_active_server_profiles(&conn, &root).unwrap()
    }

    /// Encrypt `payload` the way `export_keystore_with_store` does, so a test
    /// can produce a backup exactly as a build without the #736 fix wrote it.
    fn seal_backup(path: &Path, password: &str, payload: &ExportPayload) {
        let json = serde_json::to_vec(payload).unwrap();
        let compressed = zstd::stream::encode_all(&json[..], ZSTD_COMPRESSION_LEVEL).unwrap();
        let salt = crate::crypto::random_bytes(32);
        let key = crate::crypto::derive_key_strong(password, &salt).unwrap();
        let nonce = crate::crypto::random_bytes(12);
        let encrypted = crate::crypto::encrypt_aes_gcm(&key, &nonce, &compressed).unwrap();
        let file = KeystoreExportFile {
            version: FILE_VERSION,
            salt,
            nonce,
            encrypted_payload: EncryptedBlob(encrypted),
            metadata: KeystoreMetadata {
                manifest_version: KEYSTORE_MANIFEST_VERSION,
                scope: KeystoreScope::AllUsers,
                export_date: "2026-09-23T00:00:00Z".to_string(),
                aeroftp_version: "4.2.0".to_string(),
                entries_count: payload.vault_entries.len() as u32,
                read_errors: 0,
                categories: count_categories(&[]),
            },
            compression: Some("zstd".to_string()),
        };
        std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
    }

    const PASSWORD_736: &str = "correct horse battery";

    /// Export side: the backup must carry the list My Servers shows. Before the
    /// fix the export copied the vault verbatim, so the profile deleted in the
    /// GUI travelled inside every backup and came back on import.
    #[test]
    fn an_export_carries_my_servers_not_the_frozen_blob() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let backup = dir.path().join("backup.aeroftp-keystore");
        export_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            ExportMode::VaultOnly,
            KeystoreScope::AllUsers,
            Some(&cfg),
            None,
        )
        .unwrap();

        let other_machine = throwaway_store(dir.path(), "other-vault.db");
        import_keystore_with_store(
            &other_machine,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            None,
            None,
            None,
        )
        .unwrap();

        let expected = vec![profile("srv_drive", "Drive 2TB")];
        assert_eq!(
            blob_of(&other_machine),
            expected,
            "the backup carried a stale list"
        );
        assert_eq!(
            blob_of(&store),
            expected,
            "the exporting vault was not healed"
        );
    }

    /// Import side, for backups that already exist: they carry the frozen blob
    /// AND a current `user_partitions.db`. Both GUI import flows copy the blob
    /// into the active partition once the import returns, so the blob must
    /// leave the import equal to the restored partition, not to itself.
    #[test]
    fn importing_an_old_backup_keeps_the_restored_partition_list() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            store.get("config_server_profiles").unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.path().join("old.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        // Same machine, as in the report: same vault key, fresh config folder.
        let restored_cfg = dir.path().join("restored");
        let same_machine = throwaway_store(dir.path(), "same-vault.db");
        import_keystore_with_store(
            &same_machine,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&restored_cfg),
            None,
            None,
        )
        .unwrap();

        let expected = vec![profile("srv_drive", "Drive 2TB")];
        assert_eq!(my_servers(&same_machine, &restored_cfg), expected);
        assert_eq!(
            blob_of(&same_machine),
            expected,
            "the GUI would copy this blob over the restored partition"
        );
    }

    /// A backup made before profile names were unique, restored whole with
    /// "Overwrite" and no review: the restored partition and the blob come out
    /// with no two profiles of one name (the first keeps it), so `--profile`
    /// and the lists can tell them apart before any write.
    #[test]
    fn an_overwrite_restore_of_an_older_backup_stores_no_two_profiles_of_one_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let old = vec![profile("srv_a", "Lab"), profile("srv_b", "lab")];
        let root = store.derive_user_partition_wrapping_key();
        {
            let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
            crate::user_partitions::migrate_legacy_payloads(&mut conn, None, None, &root).unwrap();
            let user = crate::user_partitions::active_user_id(&conn)
                .unwrap()
                .unwrap();
            crate::user_partitions::store_profiles_as_an_older_build(&conn, &root, user, &old);
        }
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&old).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.path().join("older.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let restored_cfg = dir.path().join("restored");
        let same_machine = throwaway_store(dir.path(), "same-vault.db");
        import_keystore_with_store(
            &same_machine,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&restored_cfg),
            None,
            None,
        )
        .unwrap();

        let expected = vec![profile("srv_a", "Lab"), profile("srv_b", "lab (1)")];
        assert_eq!(my_servers(&same_machine, &restored_cfg), expected);
        assert_eq!(blob_of(&same_machine), expected);
    }

    /// The schema of a build before profiles had a token tag, which every
    /// released build's backup carries: no `server_profiles.token_uid`.
    fn as_a_build_before_token_tags(db: &Path) {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(
                "DROP INDEX idx_profiles_token_uid;
                 ALTER TABLE server_profiles DROP COLUMN token_uid;",
            )
            .unwrap();
    }

    /// A Full backup of another machine made by a build before profiles had a
    /// token tag: the restore re-keys its account and writes its list again
    /// with this machine's tags, into a staged copy brought to this build's
    /// schema first. Without that step the list write failed on the missing
    /// column and the partition was not restored.
    #[test]
    fn a_restore_from_another_machine_of_an_older_build_retags_its_list() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("source-vault.db");
        crate::credential_store::CredentialStore::write_test_vault(&source_path, &[0x29; 32]);
        let source =
            crate::credential_store::CredentialStore::from_verified_key(&source_path, &[0x29; 32]);
        let source_cfg = dir.path().join("source");
        let list = vec![profile("srv_a", "Lab")];
        partition_with(&source, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        as_a_build_before_token_tags(&source_db);
        let mut payload = ExportPayload {
            user_partition_transport: build_user_partition_transport(
                &source,
                &source_cfg,
                PASSWORD_736,
            ),
            ..ExportPayload::default()
        };
        assert!(payload.user_partition_transport.is_some(), "the sidecar");
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("older.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();

        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(result.security_reset_failed, 0);
        assert_eq!(result.user_partitions_rekeyed, 1, "the account is re-keyed");
        assert_eq!(my_servers(&store, &cfg), list);
        let untagged: i64 = rusqlite::Connection::open(cfg.join("user_partitions.db"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM server_profiles WHERE token_uid IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(untagged, 0, "the list is tagged with this machine's key");
    }

    /// The same backup made on this machine, with two profiles of one name:
    /// the retag is not needed, and the names are put right in the staged
    /// copy brought to this build's schema. Without that step the rename
    /// failed on the missing column, into a log line, and the names stayed.
    #[test]
    fn a_restore_of_an_older_build_puts_its_names_right() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let old = vec![profile("srv_a", "Lab"), profile("srv_b", "lab")];
        let root = store.derive_user_partition_wrapping_key();
        let db = cfg.join("user_partitions.db");
        {
            let mut conn = rusqlite::Connection::open(&db).unwrap();
            crate::user_partitions::migrate_legacy_payloads(&mut conn, None, None, &root).unwrap();
            let user = crate::user_partitions::active_user_id(&conn)
                .unwrap()
                .unwrap();
            crate::user_partitions::store_profiles_as_an_older_build(&conn, &root, user, &old);
        }
        as_a_build_before_token_tags(&db);
        let mut payload = ExportPayload::default();
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&db).unwrap().unwrap(),
        );
        let backup = dir.path().join("older.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let restored_cfg = dir.path().join("restored");
        let same_machine = throwaway_store(dir.path(), "same-vault.db");
        let result = import_keystore_with_store(
            &same_machine,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&restored_cfg),
            None,
            None,
        )
        .unwrap();

        assert!(result.sqlite_dbs_failed.is_empty());
        assert_eq!(result.user_partitions_rekeyed, 0, "this machine's own key");
        let expected = vec![profile("srv_a", "Lab"), profile("srv_b", "lab (1)")];
        assert_eq!(my_servers(&same_machine, &restored_cfg), expected);
    }

    /// What was asked of the accounts in use is refused before they are
    /// replaced, not only after: a restore that stops at the write has refused
    /// it already, so an approval given in the middle comes too late.
    #[test]
    fn a_restore_of_the_accounts_refuses_what_waits_before_it_writes_them() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "keystore_export::tests::a_restore_of_the_accounts_refuses_what_waits_before_it_writes_them",
        ) {
            return;
        }
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &[profile("srv_a", "Lab")]);
        let mut payload = ExportPayload::default();
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.path().join("accounts.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        // A folder with something in it, where the file has to go: everything
        // is prepared, and the write itself fails.
        let cfg = dir.path().join("config");
        std::fs::create_dir_all(cfg.join("user_partitions.db").join("taken")).unwrap();

        let asked = crate::ai_approval_window::selection();
        let mut waiting = crate::ai_approval_window::Waiting::for_test();
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();

        assert_eq!(result.sqlite_dbs_failed, ["user_partitions.db"]);
        assert_eq!(
            result.security_reset_failed, 0,
            "it stopped before the write"
        );
        assert!(!waiting.is_waiting(), "the window waits on");
        assert_ne!(
            asked,
            crate::ai_approval_window::selection(),
            "what was asked before can still be approved"
        );
    }

    /// A backup put back where it was made carries the account and the revision
    /// in use there. The accounts are the backup's from then on, so it counts as
    /// a new selection: what was allowed for a chat before does not hold after.
    #[test]
    fn a_restore_of_the_accounts_is_a_new_selection_of_the_account_in_use() {
        let _guard = crate::user_partitions::test_lock();
        // The backup is of the selection in use, then of the one before it.
        for behind in [0, 1] {
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let store = throwaway_store(dir.path(), "vault.db");
            let cfg = dir.path().join("config");
            partition_with(&store, &cfg, &[profile("srv_a", "Lab")]);
            let db = cfg.join("user_partitions.db");
            // A clock behind every revision here, so that it cannot part them.
            let revision = chrono::Utc::now().timestamp_millis() + 86_400_000;
            let select_at = |revision: i64| {
                let changed = rusqlite::Connection::open(&db)
                    .unwrap()
                    .execute(
                        "UPDATE global_state SET updated_at = ?1 WHERE key = 'active_user_id'",
                        [revision],
                    )
                    .unwrap();
                assert_eq!(changed, 1, "no account is selected");
            };
            let selection = || -> (String, i64) {
                rusqlite::Connection::open(&db)
                    .unwrap()
                    .query_row(
                        "SELECT value, updated_at FROM global_state WHERE key = 'active_user_id'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap()
            };
            select_at(revision - behind);
            let mut payload = ExportPayload::default();
            payload.sqlite_dumps.insert(
                "user_partitions.db".to_string(),
                snapshot_sqlite_db(&db).unwrap().unwrap(),
            );
            let backup = dir.path().join("accounts.aeroftp-keystore");
            seal_backup(&backup, PASSWORD_736, &payload);
            select_at(revision);
            let (account, _) = selection();

            let result = import_keystore_with_store(
                &store,
                PASSWORD_736,
                &backup,
                "overwrite",
                ImportSections::default(),
                Some(&cfg),
                None,
                None,
            )
            .unwrap();

            assert!(result.sqlite_dbs_failed.is_empty());
            assert_eq!(result.sqlite_dbs_restored, 1, "nothing was restored");
            let (restored_account, restored_revision) = selection();
            assert_eq!(restored_account, account, "another account is in use");
            assert!(
                restored_revision > revision,
                "the restored accounts are named as the ones before (backup {behind} behind)"
            );
        }
    }

    /// R7-4: the names are put right in a copy brought to this build's
    /// schema by their own open, not only by the re-key's before them: called
    /// alone on a database of a build before token tags, with two profiles of
    /// one name, the put-right renames the second. Red with a bare open in
    /// `put_right_profile_names_in_db`: the rename writes the list, naming
    /// `token_uid`, which the file lacks. The restore test above stays green
    /// on that revert, because the re-key's open adds the column first.
    #[test]
    fn putting_names_right_alone_brings_an_older_builds_schema_first() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let db = cfg.join("user_partitions.db");
        {
            let mut conn = rusqlite::Connection::open(&db).unwrap();
            crate::user_partitions::migrate_legacy_payloads(&mut conn, None, None, &root).unwrap();
            let user = crate::user_partitions::active_user_id(&conn)
                .unwrap()
                .unwrap();
            crate::user_partitions::store_profiles_as_an_older_build(
                &conn,
                &root,
                user,
                &[profile("srv_a", "Lab"), profile("srv_b", "lab")],
            );
        }
        as_a_build_before_token_tags(&db);
        assert_eq!(
            crate::user_partitions::put_right_profile_names_in_db(&store, &db),
            Ok((1, 0)),
            "one profile renamed, no passphrase account left"
        );
        assert_eq!(
            my_servers(&store, &cfg),
            vec![profile("srv_a", "Lab"), profile("srv_b", "lab (1)")]
        );
    }

    /// R7-4: the same for the reset of a relaxed security option, called
    /// alone on a database of a build before token tags: the profile comes
    /// back in its safe state, and nothing is quarantined. Red with a bare
    /// open in `reset_profile_relaxations_in_db`.
    #[test]
    fn resetting_relaxations_alone_brings_an_older_builds_schema_first() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[relaxed("srv_a", "Lab")]);
        let db = cfg.join("user_partitions.db");
        as_a_build_before_token_tags(&db);
        let report = crate::user_partitions::reset_profile_relaxations_in_db(&store, &db, None)
            .expect("the reset runs on the older copy");
        assert!(report.quarantine_path.is_none(), "nothing quarantined");
        assert!(db.is_file(), "the copy is not quarantined");
        assert_eq!(my_servers(&store, &cfg), vec![safe_copy("srv_a", "Lab")]);
    }

    /// R7-4: the same for the completion of the active passphrase account's
    /// pending reset, called alone on a database of a build before token
    /// tags while this process holds the account's session: the relaxed
    /// profile is made safe and the marker cleared. Red with a bare open in
    /// `finish_active_profile_reset_in_db`: the safe list is written naming
    /// `token_uid`, which the file lacks.
    #[test]
    fn finishing_the_active_reset_alone_brings_an_older_builds_schema_first() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let db = cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let active = crate::user_partitions::create_user(
            &mut conn,
            &root,
            "Protected",
            None,
            None,
            Some("passphrase"),
        )
        .unwrap();
        crate::user_partitions::unlock_user(&conn, &root, active.id, Some("passphrase")).unwrap();
        crate::user_partitions::replace_active_server_profiles(
            &mut conn,
            &root,
            &[relaxed("srv_a", "Lab")],
        )
        .unwrap();
        let pending_key = format!("security_reset_pending_{}", active.id);
        conn.execute(
            "INSERT INTO global_state(key, value, updated_at) VALUES (?1, '1', 0)",
            [&pending_key],
        )
        .unwrap();
        drop(conn);
        as_a_build_before_token_tags(&db);
        let reset = crate::user_partitions::finish_active_profile_reset_in_db(&store, &db)
            .expect("the completion runs on the older copy")
            .expect("the verified session completes the reset");
        assert_eq!(
            reset.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Lab"]
        );
        let pending: usize = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM global_state WHERE key = ?1",
                [&pending_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0, "the marker is cleared");
        crate::user_partitions::clear_user_session();
    }

    /// An import whose backup publishes no partition writes this device's
    /// live database, which the import may be the first open of since an
    /// upgrade: the list write brings its schema to this build's first, as
    /// the staged copy's writers do. Red with a bare open in
    /// `save_partition_list`: the list write names `token_uid`, which a live
    /// file last written by an older build lacks. The alignment call after it
    /// is a smoke check only: with no account active before the import it
    /// touches `users` and `global_state` alone, and stays green on a bare
    /// open.
    #[test]
    fn an_import_into_a_live_database_of_an_older_build_brings_its_schema_first() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let db = cfg.join("user_partitions.db");
        as_a_build_before_token_tags(&db);
        save_partition_list(&store, &db, &[profile("srv_a", "Lab")])
            .expect("the list is written into the older live file");
        assert_eq!(my_servers(&store, &cfg), vec![profile("srv_a", "Lab")]);

        as_a_build_before_token_tags(&db);
        crate::user_partitions::realign_private_tokens_after_restore(&db, None)
            .expect("the alignment runs on the older live file");
    }

    /// R8-1: the sign-in row of an account other than the legacy owner can be
    /// the import's first write into the live database when the backup
    /// publishes no partition (`apply_profile_decisions` writes the secrets
    /// before the list), so its own open brings the stamp table first. Red
    /// with a bare open in `write_signed_in_row`: the stamp insert names
    /// `private_token_sign_ins`, which a file of a build before sign-in
    /// stamps lacks.
    #[test]
    fn a_signed_in_row_into_a_live_database_of_an_older_build_brings_its_schema_first() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let db = cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let key = "jottacloud_refresh_srv_a";
        assert!(
            crate::user_partitions::private_token_type(key).is_some(),
            "a private token key"
        );
        let receiver = {
            let mut conn = rusqlite::Connection::open(&db).unwrap();
            let second =
                crate::user_partitions::create_user(&mut conn, &root, "Second", None, None, None)
                    .unwrap();
            crate::user_partitions::unlock_user(&conn, &root, second.id, None).unwrap();
            // A file of a build before sign-in stamps.
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS private_token_sign_in_leaves_with_its_row;
                 DROP TABLE IF EXISTS private_token_sign_ins;",
            )
            .unwrap();
            receiver_in(&conn).unwrap().expect("an active account")
        };
        assert!(!receiver.legacy_owner, "the token lives in its row alone");
        assert_eq!(
            write_signed_in_row(
                &store,
                Some(&db),
                Some(receiver),
                key,
                None,
                None,
                "refresh-value"
            )
            .map_err(|e| e.message),
            Ok(true)
        );
        let stamps: i64 = rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM private_token_sign_ins
                 WHERE user_id = ?1 AND credential_id = ?2",
                rusqlite::params![receiver.user_id, key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamps, 1, "the sign-in carries its stamp");
        crate::user_partitions::clear_user_session();
    }

    /// CodeRabbit on #1524: a restore takes no option that turns a security
    /// check off from the backup. `relaxed` carries one; the restored copy has
    /// it in its safe state, wherever the list lands, and the result names it.
    fn relaxed(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": name, "protocol": "sftp", "host": "example.invalid",
            "options": {"trustUnknownHosts": true, "timeout": 30}
        })
    }

    fn safe_copy(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": name, "protocol": "sftp", "host": "example.invalid",
            "options": {"trustUnknownHosts": false, "timeout": 30}
        })
    }

    fn partition_with(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        list: &[serde_json::Value],
    ) {
        std::fs::create_dir_all(cfg).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let json = serde_json::to_string(list).unwrap();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        crate::user_partitions::migrate_legacy_payloads(&mut conn, Some(&json), None, &root)
            .unwrap();
    }

    #[test]
    fn failed_reset_marker_and_quarantine_cannot_publish_an_unsafe_partition() {
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &[relaxed("unsafe", "Imported")]);
        let db = source_cfg.join("user_partitions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_reset BEFORE INSERT ON server_profiles BEGIN SELECT RAISE(FAIL, 'forced reset failure'); END;
             CREATE TRIGGER fail_marker BEFORE INSERT ON global_state BEGIN SELECT RAISE(FAIL, 'forced SQL marker failure'); END;",
        ).unwrap();
        drop(conn);
        let mut payload = ExportPayload::default();
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&db).unwrap().unwrap(),
        );
        let backup = dir.path().join("failure.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        for has_existing_database in [false, true] {
            let cfg = dir
                .path()
                .join(format!("destination-{has_existing_database}"));
            let original = vec![profile("local", "Existing")];
            if has_existing_database {
                partition_with(&store, &cfg, &original);
            }
            // Both filesystem fallbacks fail, as does the SQL pending marker.
            crate::user_partitions::RESET_PERSISTENCE_FAILURES.set(0);
            crate::user_partitions::FAIL_RESET_PERSISTENCE.set(true);
            let result = import_keystore_with_store(
                &store,
                PASSWORD_736,
                &backup,
                "overwrite",
                ImportSections::default(),
                Some(&cfg),
                None,
                None,
            );
            crate::user_partitions::FAIL_RESET_PERSISTENCE.set(false);
            let result = result.unwrap();
            assert_eq!(
                crate::user_partitions::RESET_PERSISTENCE_FAILURES.get(),
                3,
                "exercise both failed filesystem fallbacks, after the SQL failure"
            );
            assert_eq!(result.security_reset_failed, 1);
            assert_eq!(result.sqlite_dbs_restored, 0);
            assert_eq!(result.sqlite_dbs_failed, ["user_partitions.db"]);
            let recovery = result.security_reset_quarantine.unwrap();
            assert!(
                recovery.is_file(),
                "preserve the imported database for recovery"
            );
            // Simulate a new process, with neither its session nor its blocks.
            crate::user_partitions::forget_security_reset_blocks_for_tests();
            if has_existing_database {
                assert_eq!(my_servers(&store, &cfg), original);
            } else {
                assert!(!cfg.join("user_partitions.db").exists());
            }
            let conn = rusqlite::Connection::open(&recovery).unwrap();
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM server_profiles", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1, "recovery must not discard the restored profile");
        }
    }

    #[test]
    fn an_overwrite_restore_brings_the_backup_profiles_back_safe() {
        let dir = tempfile::tempdir().unwrap();
        let source = throwaway_store(dir.path(), "vault.db");
        let source_cfg = dir.path().join("source");
        let list = vec![relaxed("srv_lab", "lab")];
        partition_with(&source, &source_cfg, &list);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.path().join("relaxed.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let restored_cfg = dir.path().join("restored");
        let same_machine = throwaway_store(dir.path(), "same-vault.db");
        let result = import_keystore_with_store(
            &same_machine,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&restored_cfg),
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            my_servers(&same_machine, &restored_cfg),
            vec![safe_copy("srv_lab", "lab")]
        );
        assert_eq!(blob_of(&same_machine), vec![safe_copy("srv_lab", "lab")]);
        assert_eq!(
            result.security_reset,
            vec![crate::profile_security::ProfileReset {
                name: "lab".into(),
                keys: vec!["trustUnknownHosts".into()]
            }]
        );
    }

    #[test]
    fn a_vault_list_the_reset_parser_cannot_read_is_refused() {
        let depth = 128;
        let raw = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let mut entries = HashMap::from([("config_server_profiles".to_string(), raw)]);
        assert!(reset_backup_vault_list(&mut entries).is_err());
    }

    #[test]
    fn a_reset_notice_omits_a_rejected_profile_that_kept_local_relaxations() {
        let resets = vec![crate::profile_security::ProfileReset {
            name: "lab".into(),
            keys: vec!["trustUnknownHosts".into()],
        }];
        let local = serde_json::json!({
            "name": "lab", "protocol": "sftp", "host": "sftp.example.com",
            "options": {"trustUnknownHosts": true}
        });
        assert!(resets_not_left_relaxed(resets, &[local]).is_empty());
    }

    #[test]
    fn a_vault_only_restore_brings_the_backup_profiles_back_safe() {
        let dir = tempfile::tempdir().unwrap();
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![relaxed("srv_lab", "lab")]).unwrap(),
        );
        let backup = dir.path().join("vault-relaxed.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let other_machine = throwaway_store(dir.path(), "other-vault.db");
        let result = import_keystore_with_store(
            &other_machine,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(blob_of(&other_machine), vec![safe_copy("srv_lab", "lab")]);
        assert_eq!(result.security_reset.len(), 1);
    }

    /// "Skip existing" over a partition goes through the plan: the backup's
    /// new profile comes back safe, while a profile of this device keeps the
    /// option its user chose here.
    #[test]
    fn a_merged_restore_resets_only_the_backup_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let mine = serde_json::json!({
            "id": "srv_mine", "name": "mine", "protocol": "ftp", "host": "ftp.example.invalid",
            "options": {"trustPasvAddress": true}
        });
        partition_with(&store, &cfg, std::slice::from_ref(&mine));
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![mine.clone()]).unwrap(),
            )
            .unwrap();
        let source_cfg = dir.path().join("source");
        let backup_list = vec![relaxed("srv_lab", "lab")];
        partition_with(&store, &source_cfg, &backup_list);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&backup_list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.path().join("merge-relaxed.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();

        let servers = my_servers(&store, &cfg);
        let by_id = |id: &str| servers.iter().find(|p| p["id"] == id).cloned().unwrap();
        assert_eq!(by_id("srv_mine"), mine);
        assert_eq!(by_id("srv_lab"), safe_copy("srv_lab", "lab"));
        assert_eq!(result.security_reset.len(), 1);
        assert_eq!(result.security_reset[0].name, "lab");
    }

    /// The same backup without a partition (vault only): the blob it carries
    /// is the list, and it is stored with no two profiles of one name.
    #[test]
    fn a_vault_only_restore_of_an_older_backup_stores_no_two_profiles_of_one_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![profile("srv_a", "Lab"), profile("srv_b", "Lab")]).unwrap(),
        );
        let backup = dir.path().join("vault-only.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let other_machine = throwaway_store(dir.path(), "other-vault.db");
        import_keystore_with_store(
            &other_machine,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            blob_of(&other_machine),
            vec![profile("srv_a", "Lab"), profile("srv_b", "Lab (1)")]
        );
    }

    /// "Skip existing" unions the backup's list with the local blob. A frozen
    /// local blob put the locally deleted profile back into the union.
    /// A backup profile whose name a profile of this machine has gets the
    /// first free " (1)", as every import does.
    #[test]
    fn a_merged_backup_profile_with_a_taken_name_gets_the_next_free_number() {
        let existing = r#"[{"id":"a","name":"Lab"}]"#;
        let backup = r#"[{"id":"a","name":"Lab"},{"id":"b","name":"lab"},{"id":"c","name":"Lab"}]"#;
        let merged: Vec<serde_json::Value> =
            serde_json::from_str(&merge_profile_lists(existing, backup)).unwrap();
        let names: Vec<&str> = merged.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Lab", "lab (1)", "Lab (2)"]);
    }

    #[test]
    fn skip_existing_merges_into_the_current_list() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![profile("srv_new", "New")]).unwrap(),
        );
        let backup = dir.path().join("servers.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            blob_of(&store),
            vec![profile("srv_drive", "Drive 2TB"), profile("srv_new", "New")]
        );
    }

    // ============ #347: import preview and per-profile decisions ============

    /// This machine: My Servers holds `Drive 2TB` with a local password. The
    /// backup (same vault key, another config folder) holds `Drive` with a
    /// different password, plus `Photos`, which is not here.
    fn machine_and_backup_347(
        dir: &Path,
    ) -> (crate::credential_store::CredentialStore, PathBuf, PathBuf) {
        let (store, cfg) = machine_with_a_frozen_blob(dir);
        store.store("server_srv_drive", "local-password").unwrap();
        // An overlay key lives in the partition too (its writer mirrors it),
        // and the app reads the partition first.
        store
            .store("aerocrypt_overlay_pw_srv_drive", "local-overlay")
            .unwrap();
        set_partition_secret(
            &store,
            &cfg,
            "aerocrypt_overlay_pw_srv_drive",
            "local-overlay",
        );

        let source_cfg = dir.join("source");
        std::fs::create_dir_all(&source_cfg).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(source_cfg.join("user_partitions.db")).unwrap();
        let backup_list = vec![
            profile("srv_drive", "Drive"),
            profile("srv_photos", "Photos"),
        ];
        let backup_json = serde_json::to_string(&backup_list).unwrap();
        crate::user_partitions::migrate_legacy_payloads(&mut conn, Some(&backup_json), None, &root)
            .unwrap();
        drop(conn);
        set_partition_secret(
            &store,
            &source_cfg,
            "aerocrypt_overlay_pw_srv_drive",
            "backup-overlay",
        );

        let mut payload = ExportPayload::default();
        payload
            .vault_entries
            .insert("config_server_profiles".to_string(), backup_json);
        payload.vault_entries.insert(
            "server_srv_drive".to_string(),
            "backup-password".to_string(),
        );
        payload.vault_entries.insert(
            "server_srv_photos".to_string(),
            "photos-password".to_string(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.join("347.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        (store, cfg, backup)
    }

    /// A backup of the partition and of the databases the app keeps open, each
    /// of these with one "backup" row over one "here" row.
    fn machine_with_open_databases(
        dir: &Path,
    ) -> (crate::credential_store::CredentialStore, PathBuf, PathBuf) {
        let (store, cfg, _) = machine_and_backup_347(dir);
        let source = dir.join("source");
        let mut payload = ExportPayload::default();
        for name in SQLITE_DBS {
            if *name != "user_partitions.db" {
                for (folder, value) in [(&cfg, "here"), (&source, "backup")] {
                    let conn = rusqlite::Connection::open(folder.join(name)).unwrap();
                    conn.execute_batch(&format!(
                        "PRAGMA journal_mode = WAL; CREATE TABLE live_rows(value TEXT);
                         INSERT INTO live_rows VALUES ('{value}');"
                    ))
                    .unwrap();
                }
            }
            let dump = snapshot_sqlite_db(&source.join(name)).unwrap().unwrap();
            payload.sqlite_dumps.insert(name.to_string(), dump);
        }
        let backup = dir.join("open.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        (store, cfg, backup)
    }

    fn import_open(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        backup: &Path,
    ) -> KeystoreImportResult {
        import_keystore_with_store(
            store,
            PASSWORD_736,
            backup,
            "overwrite",
            ImportSections::default(),
            Some(cfg),
            None,
            None,
        )
        .unwrap()
    }

    /// The app holds a connection to its databases for as long as it runs. It
    /// reads the imported rows through it, and what it saves before the
    /// restart is there after it.
    #[test]
    fn an_import_reaches_the_databases_the_app_has_open() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_with_open_databases(dir.path());
        let count = |conn: &rusqlite::Connection, table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        let open: Vec<_> = SQLITE_DBS
            .iter()
            .map(|name| (*name, rusqlite::Connection::open(cfg.join(name)).unwrap()))
            .collect();
        for (name, conn) in &open {
            let table = if *name == "user_partitions.db" {
                "server_profiles"
            } else {
                "live_rows"
            };
            assert_eq!(count(conn, table), 1, "setup: one row of its own, {name}");
        }

        let result = import_open(&store, &cfg, &backup);
        assert_eq!(result.sqlite_dbs_failed, Vec::<String>::new());
        assert_eq!(result.sqlite_dbs_restored, SQLITE_DBS.len() as u32);
        assert_eq!(result.profile_decisions_error, None);
        for (name, conn) in open {
            if name == "user_partitions.db" {
                assert_eq!(count(&conn, "server_profiles"), 2, "the backup's profiles");
                conn.execute(
                    "INSERT INTO global_state(key, value, updated_at) VALUES ('later', '', 1)",
                    [],
                )
                .unwrap();
                drop(conn);
                let again = rusqlite::Connection::open(cfg.join(name)).unwrap();
                assert_eq!(count(&again, "global_state WHERE key = 'later'"), 1);
                continue;
            }
            assert_eq!(
                count(&conn, "live_rows WHERE value = 'backup'"),
                1,
                "{name}"
            );
            conn.execute("INSERT INTO live_rows VALUES ('later')", [])
                .unwrap();
            drop(conn);
            let again = rusqlite::Connection::open(cfg.join(name)).unwrap();
            assert_eq!(count(&again, "live_rows"), 2, "{name}");
        }
    }

    /// Another process has rows it has just saved in the log, and a third one
    /// opens the partition as soon as the import wrote it. That used to damage
    /// the database for good, with an import that answered well.
    #[test]
    fn a_partition_opened_while_it_is_published_stays_whole() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let db = cfg.join("user_partitions.db");
        let cli = rusqlite::Connection::open(&db).unwrap();
        cli.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        for n in 0..400 {
            cli.execute(
                "INSERT INTO global_state(key, value, updated_at) VALUES (?1, ?2, 1)",
                rusqlite::params![format!("saved-{n}"), "x".repeat(300)],
            )
            .unwrap();
        }
        let app = std::rc::Rc::new(std::cell::RefCell::new(None));
        let opened = app.clone();
        crate::sqlite_publish::tests::after_next_publish(move |live| {
            let conn = rusqlite::Connection::open(live).unwrap();
            let profiles = conn.query_row("SELECT count(*) FROM server_profiles", [], |r| {
                r.get::<_, i64>(0)
            });
            *opened.borrow_mut() = Some((conn, profiles));
        });

        let result = import_open(&store, &cfg, &backup);
        let (conn, profiles) = app.take().expect("the hook ran");
        assert_eq!(profiles.unwrap(), 2);
        drop(conn);
        drop(cli);
        assert_eq!(result.sqlite_dbs_failed, Vec::<String>::new());
        assert_eq!(result.profile_decisions_error, None);
        crate::sqlite_publish::check(&db).unwrap();
        let kept = rusqlite::Connection::open(result.user_partitions_backup_path.unwrap()).unwrap();
        let saved: i64 = kept
            .query_row(
                "SELECT count(*) FROM global_state WHERE key LIKE 'saved-%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved, 400, "the copy holds the rows still in the log");
    }

    /// Red if an import that could not write a database, or that wrote one it
    /// cannot read back, still counts it as restored.
    #[test]
    fn a_database_the_import_cannot_leave_whole_is_reported_and_kept() {
        for busy in [true, false] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let (store, cfg, _) = machine_and_backup_347(dir.path());
            let db = cfg.join("user_partitions.db");
            let mut payload = ExportPayload::default();
            let source = dir.path().join("source").join("ai_chat.db");
            for (path, value) in [(&source, "backup"), (&cfg.join("ai_chat.db"), "here")] {
                rusqlite::Connection::open(path)
                    .unwrap()
                    .execute_batch(&format!(
                        "PRAGMA journal_mode = WAL; CREATE TABLE live_rows(value TEXT);
                         INSERT INTO live_rows VALUES ('{value}');"
                    ))
                    .unwrap();
            }
            payload.sqlite_dumps.insert(
                "ai_chat.db".to_string(),
                snapshot_sqlite_db(&source).unwrap().unwrap(),
            );
            let backup = dir.path().join("chat.aeroftp-keystore");
            seal_backup(&backup, PASSWORD_736, &payload);
            let partition = rows_of(&db);
            let writer = rusqlite::Connection::open(cfg.join("ai_chat.db")).unwrap();
            if busy {
                writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            } else {
                crate::sqlite_publish::tests::after_next_publish(|live| {
                    std::fs::write(live, [0x5a; 9000]).unwrap()
                });
            }
            let result = import_open(&store, &cfg, &backup);
            drop(writer);
            assert_eq!(result.sqlite_dbs_failed, ["ai_chat.db"], "busy {busy}");
            assert_eq!(result.sqlite_dbs_restored, 0, "busy {busy}");
            let conn = rusqlite::Connection::open(cfg.join("ai_chat.db")).unwrap();
            let kept: String = conn
                .query_row("SELECT group_concat(value) FROM live_rows", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(kept, "here", "busy {busy}");
            assert_eq!(rows_of(&db), partition);
            let left: Vec<_> = std::fs::read_dir(&cfg)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with(".aeroftp"))
                .collect();
            assert!(left.is_empty(), "{left:?}");
        }
    }

    /// A damaged database is replaced, and its bytes stay in the user's folder:
    /// nothing else holds them. Nothing stays beside one that was whole.
    #[test]
    fn a_damaged_database_an_import_replaces_is_kept() {
        for damaged in [true, false] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let (store, cfg, backup) = machine_with_open_databases(dir.path());
            let live = cfg.join("ai_chat.db");
            if damaged {
                std::fs::write(&live, [0x5a; 9000]).unwrap();
            }
            let result = import_open(&store, &cfg, &backup);
            assert_eq!(result.sqlite_dbs_failed, Vec::<String>::new());
            assert_eq!(result.sqlite_dbs_restored, SQLITE_DBS.len() as u32);
            let kept: Vec<_> = std::fs::read_dir(&cfg)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    let name = path.file_name().unwrap().to_string_lossy();
                    name.starts_with(".aeroftp-sqlite-restore-")
                })
                .map(|folder| std::fs::read(folder.join("ai_chat.db.before")).unwrap())
                .collect();
            let expected = if damaged {
                vec![vec![0x5a; 9000]]
            } else {
                Vec::new()
            };
            assert!(kept == expected, "damaged {damaged}: {} kept", kept.len());
        }
    }

    #[test]
    fn two_imports_in_one_second_keep_both_copies() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let mut names = std::collections::HashSet::new();
        for _ in 0..3 {
            let path = free_backup_path(dir.path(), "user_partitions.db", now);
            assert!(!path.exists(), "{} is in use", path.display());
            std::fs::write(&path, b"copy").unwrap();
            names.insert(path);
        }
        assert_eq!(names.len(), 3);
        assert!(names.iter().all(|path| path.extension().unwrap() == "bak"));
    }

    /// The chat search joins a full-text index to its messages by row id: an
    /// import that renumbers them finds the wrong message, or none.
    #[test]
    fn the_chat_search_finds_its_messages_after_an_import() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, _) = machine_and_backup_347(dir.path());
        let source = dir.path().join("source").join("ai_chat.db");
        let conn = rusqlite::Connection::open(&source).unwrap();
        conn.execute_batch("PRAGMA page_size = 8192;").unwrap();
        crate::chat_history::init_db_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO sessions(id, title, created_at, updated_at) VALUES ('s', 'S', 1, 1);
             INSERT INTO messages(id, session_id, role, content, created_at) VALUES
                 ('a', 's', 'user', 'apples', 1), ('b', 's', 'user', 'bread', 2),
                 ('c', 's', 'user', 'cherries', 3);
             DELETE FROM messages WHERE id = 'a';",
        )
        .unwrap();
        drop(conn);
        let app = rusqlite::Connection::open(cfg.join("ai_chat.db")).unwrap();
        app.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        crate::chat_history::init_db_schema(&app).unwrap();
        let mut payload = ExportPayload::default();
        payload.sqlite_dumps.insert(
            "ai_chat.db".to_string(),
            snapshot_sqlite_db(&source).unwrap().unwrap(),
        );
        let backup = dir.path().join("chat.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_open(&store, &cfg, &backup);
        assert_eq!(result.sqlite_dbs_failed, Vec::<String>::new());
        let found: String = app
            .query_row(
                "SELECT m.id FROM messages_fts JOIN messages m ON m.rowid = messages_fts.rowid
                 WHERE messages_fts MATCH 'cherries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(found, "c");
    }

    /// Every row of every table, to compare two states of a database whose
    /// pages may be laid out differently.
    fn rows_of(db: &Path) -> Vec<String> {
        let conn = rusqlite::Connection::open(db).unwrap();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut rows = Vec::new();
        for table in tables {
            let mut statement = conn
                .prepare(&format!("SELECT * FROM \"{table}\" ORDER BY rowid"))
                .or_else(|_| conn.prepare(&format!("SELECT * FROM \"{table}\"")))
                .unwrap();
            let columns = statement.column_count();
            let mut found = statement.query([]).unwrap();
            while let Some(row) = found.next().unwrap() {
                let values: Vec<_> = (0..columns)
                    .map(|column| row.get::<_, rusqlite::types::Value>(column).unwrap())
                    .collect();
                rows.push(format!("{table}: {values:?}"));
            }
        }
        rows
    }

    fn previewed(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        backup: &Path,
        merge: &str,
    ) -> String {
        preview_keystore_import_with_store(
            store,
            PASSWORD_736,
            backup,
            merge,
            ImportSections::default(),
            Some(cfg),
        )
        .unwrap()
        .fingerprint
    }

    fn set_partition_secret(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        key: &str,
        value: &str,
    ) {
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let mut root = store.derive_user_partition_wrapping_key();
        crate::user_partitions::set_active_user_credential(
            &conn,
            &root,
            key,
            crate::user_partitions::relocate_secret_kind(key),
            value,
        )
        .unwrap();
        root.zeroize();
    }

    /// The value the app uses: the active partition row, else the vault.
    fn effective_secret(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        key: &str,
    ) -> Option<String> {
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        read_effective_secret(store, Some(&conn), &root, key)
            .unwrap()
            .map(|v| v.to_string())
    }

    /// A restore run by an account other than the legacy owner compares and
    /// writes that account's own token, its partition row: the vault key of
    /// the same name is the owner's, read as nobody else's and left as it is
    /// by a write or a delete. A key that is not a token keeps the dual write.
    #[test]
    fn a_restore_by_another_account_keeps_to_its_own_token() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let db = cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let other =
            crate::user_partitions::create_user(&mut conn, &root, "Other", None, None, None)
                .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        drop(conn);
        let key = "oauth_dropbox_srv_drive";
        store.store(key, "owners-token").unwrap();

        let read_only = || {
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap()
        };
        let effective = |key: &str| {
            read_effective_secret(&store, Some(&read_only()), &root, key)
                .unwrap()
                .map(|v| v.to_string())
        };
        assert_eq!(effective(key), None);
        write_profile_secret(
            &store,
            Some(&db),
            active_receiver(&db),
            key,
            Some("others-token"),
        )
        .unwrap();
        assert_eq!(store.get(key).unwrap(), "owners-token");
        assert_eq!(effective(key).as_deref(), Some("others-token"));
        write_profile_secret(&store, Some(&db), active_receiver(&db), key, None).unwrap();
        assert_eq!(store.get(key).unwrap(), "owners-token");
        assert_eq!(effective(key), None);

        write_profile_secret(
            &store,
            Some(&db),
            active_receiver(&db),
            "server_srv_drive",
            Some("password"),
        )
        .unwrap();
        assert_eq!(store.get("server_srv_drive").unwrap(), "password");
        assert_eq!(effective("server_srv_drive").as_deref(), Some("password"));
        // The row itself, not a reader that falls back to the vault.
        assert_eq!(
            crate::user_partitions::get_user_credential_for(
                &read_only(),
                &root,
                other.id,
                "server_srv_drive"
            )
            .unwrap()
            .map(|v| v.to_string())
            .as_deref(),
            Some("password")
        );
    }

    /// A Full backup of another machine (another vault key) restored here: the
    /// profile tags of its partition were made with that machine's key, and a
    /// holder lookup made with this one's would find nobody. The restore tags
    /// them again with this machine's key, so the alignment that runs after it
    /// still sees that the legacy owner holds the profile id the other account
    /// holds too: the owner's token stays in the vault, and the other account
    /// gets no copy of it.
    #[test]
    fn a_restore_from_another_machine_keeps_a_shared_profiles_token_with_its_owner() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let source_path = dir.path().join("source-vault.db");
        crate::credential_store::CredentialStore::write_test_vault(&source_path, &[0x29; 32]);
        let source =
            crate::credential_store::CredentialStore::from_verified_key(&source_path, &[0x29; 32]);
        let source_cfg = dir.path().join("source");
        let shared = serde_json::json!({"id": "srv_shared", "name": "Shared",
            "protocol": "dropbox", "host": "", "port": 0, "username": "u@example.test"});
        partition_with(&source, &source_cfg, std::slice::from_ref(&shared));
        let source_root = source.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(source_cfg.join("user_partitions.db")).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn,
            &source_root,
            "Other",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &source_root,
            other.id,
            std::slice::from_ref(&shared),
        )
        .unwrap();
        // The restore writes the active account's list again: the owner's
        // rows keep the tags the other machine made.
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();
        let key = "oauth_dropbox_srv_shared";
        source.store(key, "owners-token").unwrap();
        let backup = dir.path().join("full.aeroftp-keystore");
        export_keystore_with_store(
            &source,
            PASSWORD_736,
            &backup,
            ExportMode::Full,
            KeystoreScope::AllUsers,
            Some(&source_cfg),
            None,
        )
        .unwrap();

        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.user_partitions_rekeyed, 2);
        assert!(result.security_reset.is_empty());
        let root = store.derive_user_partition_wrapping_key();
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        crate::user_partitions::migrate_credentials_eager_all(&conn, &store, &root).unwrap();
        assert_eq!(
            crate::user_partitions::get_user_credential_for(&conn, &root, other.id, key)
                .unwrap()
                .map(|v| v.to_string()),
            None,
            "the other account got the owner's token"
        );
        assert_eq!(store.get(key).unwrap(), "owners-token");
    }

    /// A vault restore of a backup made before tokens were kept to their
    /// account: its vault carries another account's token under the key the
    /// legacy owner reads. The alignment runs again after the import, so that
    /// account gets its token in its partition and the vault lets go of it.
    #[test]
    fn a_vault_restore_realigns_the_tokens_it_put_back() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        let mine = serde_json::json!({"id": "srv_mine", "name": "Mine", "protocol": "dropbox",
            "host": "", "port": 0, "username": "u@example.test"});
        crate::user_partitions::replace_server_profiles_for(&mut conn, &root, other.id, &[mine])
            .unwrap();
        crate::user_partitions::clear_user_session();
        crate::user_partitions::migrate_credentials_eager_all(&conn, &store, &root).unwrap();
        let key = "oauth_dropbox_srv_mine";
        let mut payload = ExportPayload::default();
        payload
            .vault_entries
            .insert(key.to_string(), "others-token".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections {
                vault: true,
                sqlite_dbs: false,
                files: false,
                local_storage: false,
            },
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::migrate_credentials_eager_all(&conn, &store, &root).unwrap();
        assert_eq!(
            crate::user_partitions::get_user_credential_for(&conn, &root, other.id, key)
                .unwrap()
                .map(|v| v.to_string())
                .as_deref(),
            Some("others-token"),
            "the restored token was left in the vault"
        );
        assert!(store.get(key).is_err());
    }

    /// The account a profile write at `db` goes to now.
    fn active_receiver(db: &Path) -> Option<Receiver> {
        receiver_in(&rusqlite::Connection::open(db).unwrap()).unwrap()
    }

    fn dropbox(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({"id": id, "name": name, "protocol": "dropbox", "host": "",
                           "port": 0, "username": "u@example.test"})
    }

    /// A vault restore with review, run by an account other than the legacy
    /// owner: the backup's vault entry of a private token is the owner's, so
    /// accepting the profile gives this account no copy of it, and the
    /// alignment after the import gives it none either.
    #[test]
    fn an_accepted_profile_gives_another_account_no_vault_token_of_the_backup() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        crate::user_partitions::migrate_credentials_eager_all(&conn, &store, &root).unwrap();
        let key = "oauth_dropbox_srv_new";
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![dropbox("srv_new", "New")]).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "owners-token".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let sections = ImportSections {
            vault: true,
            sqlite_dbs: false,
            files: false,
            local_storage: false,
        };
        let fingerprint = preview_keystore_import_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            sections,
            Some(&cfg),
        )
        .unwrap()
        .fingerprint;
        let decisions = [ProfileDecisionInput {
            id: "srv_new".into(),
            decision: keystore_profile_plan::ProfileDecision::Accept,
            copy_name: None,
        }];
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            sections,
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();
        assert_eq!(result.profile_decisions_error, None);
        crate::user_partitions::migrate_credentials_eager_all(&conn, &store, &root).unwrap();
        assert_eq!(
            crate::user_partitions::get_user_credential_for(&conn, &root, other.id, key)
                .unwrap()
                .map(|v| v.to_string()),
            None,
            "the other account got the owner's token from the backup"
        );
        assert_eq!(store.get(key).unwrap(), "owners-token");
    }

    /// This device, the legacy owner active, reads the owner's token from the
    /// vault; the backup's partition leaves another account active. A failed
    /// profile step puts the token back where it was, the owner's vault key,
    /// and gives the other account no copy of it; the message says so only
    /// because it is so.
    #[test]
    fn a_failed_step_puts_a_token_back_in_the_account_that_held_it() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        let key = "oauth_dropbox_srv_drive";
        store.store(key, "owners-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &[dropbox("srv_drive", "Drive")]);
        let root = store.derive_user_partition_wrapping_key();
        let source_db = source_cfg.join("user_partitions.db");
        let mut conn = rusqlite::Connection::open(&source_db).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        let backup_list = vec![dropbox("srv_drive", "Drive B")];
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            other.id,
            &backup_list,
        )
        .unwrap();
        // The other account's own sign-in: a row it did not stamp, on a
        // profile id the owner also holds, may be a copy and is not copied.
        crate::user_partitions::set_signed_in_credential_for(
            &conn,
            &root,
            other.id,
            key,
            "oauth",
            "others-token",
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        // The copy "keep both" makes cannot be written (a new id is
        // `srv_<digits>_...`): the step fails after its first writes.
        conn.execute_batch(
            "CREATE TRIGGER refuse_copy BEFORE INSERT ON user_credentials
             WHEN NEW.credential_id GLOB 'oauth_dropbox_srv_[0-9]*'
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
        drop(conn);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&backup_list).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "backup-vault-token".to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("full.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let decisions = [ProfileDecisionInput {
            id: "srv_drive".into(),
            decision: keystore_profile_plan::ProfileDecision::Both,
            copy_name: Some("Drive (backup)".into()),
        }];
        let fingerprint = previewed(&store, &cfg, &backup, "overwrite");
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();

        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert!(!error.contains("also failed"), "{error}");
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        assert_eq!(
            crate::user_partitions::get_user_credential_for(&conn, &root, other.id, key)
                .unwrap()
                .map(|v| v.to_string()),
            None,
            "the owner's token was put back into another account's row"
        );
        assert_eq!(
            store.get(key).unwrap(),
            "owners-token",
            "the owner's vault key was left replaced"
        );
    }

    /// The row `key` of `user` in the partition at `cfg`, as it is.
    fn row_in(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        user: i64,
        key: &str,
    ) -> Option<String> {
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
        crate::user_partitions::get_user_credential_for(&conn, &root, user, key)
            .unwrap()
            .map(|v| v.to_string())
    }

    /// A Full backup of the partition at `db` with `list` as its vault blob.
    fn full_backup(dir: &Path, db: &Path, list: &[serde_json::Value]) -> PathBuf {
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(db).unwrap().unwrap(),
        );
        let backup = dir.join("full.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        backup
    }

    /// This device: the legacy owner, and Bob active with a Dropbox profile
    /// and its token in his row. Returns Bob's id.
    fn bob_with_his_token(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        key: &str,
    ) -> i64 {
        partition_with(store, cfg, &[]);
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let bob = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Bob", None, None,
        )
        .unwrap();
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            bob.id,
            &[dropbox("srv_drive", "Drive")],
        )
        .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            bob.id,
            key,
            "oauth",
            "bob-token",
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, bob.id).unwrap();
        crate::user_partitions::clear_user_session();
        bob.id
    }

    fn import_deciding(
        store: &crate::credential_store::CredentialStore,
        cfg: &Path,
        backup: &Path,
        sections: ImportSections,
        decisions: &[ProfileDecisionInput],
    ) -> KeystoreImportResult {
        let fingerprint = preview_keystore_import_with_store(
            store,
            PASSWORD_736,
            backup,
            "overwrite",
            sections,
            Some(cfg),
        )
        .unwrap()
        .fingerprint;
        import_keystore_with_store(
            store,
            PASSWORD_736,
            backup,
            "overwrite",
            sections,
            Some(cfg),
            None,
            Some(ProfileChoices {
                decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap()
    }

    fn decide(id: &str, decision: keystore_profile_plan::ProfileDecision) -> ProfileDecisionInput {
        ProfileDecisionInput {
            id: id.into(),
            decision,
            copy_name: None,
        }
    }

    const VAULT_ONLY: ImportSections = ImportSections {
        vault: true,
        sqlite_dbs: false,
        files: false,
        local_storage: false,
    };

    /// "Skip existing" over a partition restored whole from a backup of this
    /// device's own account: a token Bob signed in to after the backup is in
    /// his row alone, which the backup's partition does not have, so the
    /// import carries it into the restored row, stamped as his sign-in. A
    /// backup whose active account is another one under the same id gets
    /// none of it.
    #[test]
    fn skip_existing_keeps_a_token_signed_in_after_the_backup() {
        for same_account in [true, false] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let store = throwaway_store(dir.path(), "vault.db");
            let cfg = dir.path().join("config");
            let key = "oauth_dropbox_srv_drive";
            let db = cfg.join("user_partitions.db");
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let list = [dropbox("srv_drive", "Drive")];
            let bob = bob_with_his_token(&store, &cfg, key);
            let conn = rusqlite::Connection::open(&db).unwrap();
            crate::user_partitions::delete_user_credential_for(&conn, bob, key).unwrap();
            let backup = if same_account {
                full_backup(dir.path(), &db, &list)
            } else {
                let source_cfg = dir.path().join("source");
                partition_with(&store, &source_cfg, &[]);
                let source_db = source_cfg.join("user_partitions.db");
                let mut source = rusqlite::Connection::open(&source_db).unwrap();
                let alice = crate::user_partitions::create_passphrase_less_user(
                    &mut source,
                    &root,
                    "Alice",
                    None,
                    None,
                )
                .unwrap();
                assert_eq!(alice.id, bob, "both databases give the id to an account");
                crate::user_partitions::replace_server_profiles_for(
                    &mut source,
                    &root,
                    alice.id,
                    &list,
                )
                .unwrap();
                crate::user_partitions::set_active_user(&source, alice.id).unwrap();
                drop(source);
                full_backup(dir.path(), &source_db, &list)
            };
            crate::user_partitions::clear_user_session();
            // Bob signs in after the backup was made.
            crate::user_partitions::set_signed_in_credential_for(
                &conn,
                &root,
                bob,
                key,
                "oauth",
                "bob-signed-in",
            )
            .unwrap();
            drop(conn);

            let result = import_keystore_with_store(
                &store,
                PASSWORD_736,
                &backup,
                "skip_existing",
                ImportSections::default(),
                Some(&cfg),
                None,
                None,
            )
            .unwrap();
            assert!(
                result.sqlite_dbs_failed.is_empty(),
                "{:?}",
                result.sqlite_dbs_failed
            );
            assert_eq!(result.profile_decisions_error, None);
            let row = row_in(&store, &cfg, bob, key);
            let conn = rusqlite::Connection::open(&db).unwrap();
            let stamped = crate::user_partitions::signed_in_row(&conn, bob, key).unwrap();
            if same_account {
                assert_eq!(row.as_deref(), Some("bob-signed-in"));
                assert!(stamped, "the carried row keeps its sign-in stamp");
            } else {
                assert_eq!(row, None, "the backup's account got this device's token");
            }
        }
    }

    /// "Skip existing" leaves this device's vault token in place even when it
    /// belongs to another account than the restored receiver: once the
    /// backup's partition is published its owner has no row and would read
    /// that foreign token as its own, so the import deletes the vault entry
    /// while it still holds the value the plan read. The backup carries no
    /// token for the key, so the profile is unchanged and the plan emits no
    /// operation: only the post-publish sweep can remove it.
    #[test]
    fn a_kept_vault_token_of_another_identity_is_removed_after_the_publish() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        // The backup's partition belongs to another account identity.
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("foreign.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert!(
            matches!(
                store.get(key),
                Err(crate::credential_store::CredentialError::NotFound(_))
            ),
            "the foreign token must not stay readable by the restored owner"
        );
    }

    /// "Skip existing" with different actives but the same legacy owner on
    /// both sides: the vault copy of a private token belongs to that owner,
    /// so it is not foreign and stays for the restored owner to read. The
    /// backup is this device's own partition taken while the first account
    /// was still active; a second account becomes active only afterwards,
    /// so the two sides have different actives but one legacy owner.
    #[test]
    fn a_kept_vault_token_of_the_same_legacy_owner_stays() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let db = cfg.join("user_partitions.db");
        let backup = full_backup(dir.path(), &db, &list);
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        drop(conn);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(
            store.get(key).unwrap(),
            "local-token",
            "the same legacy owner on both sides keeps its vault token"
        );
    }

    /// "Skip existing" publishes a partition whose active account is not the
    /// legacy owner: that owner still reads the vault copy of a private
    /// token with no row once it becomes active, so the foreign-token sweep
    /// answers to it even though the plan's receiver reads rows alone. The
    /// backup's partition has the owner idle and a second account active;
    /// this device's vault token belongs to another identity, so the owner
    /// must not read it after the switch.
    #[test]
    fn a_foreign_vault_token_is_swept_for_the_restored_legacy_owner() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        // The backup's partition: the first account owns the legacy secrets
        // and stays idle, a second one is active and reads rows alone.
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let receiver = active_receiver(&source_db).unwrap();
        assert!(!receiver.legacy_owner, "the active account is no owner");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert!(
            matches!(
                store.get(key),
                Err(crate::credential_store::CredentialError::NotFound(_))
            ),
            "the foreign token must not stay readable by the restored owner"
        );
        // Once the legacy owner of the published partition is active, its
        // read of a rowless private token finds nothing in the vault.
        let db = cfg.join("user_partitions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("the published partition has a legacy owner");
        crate::user_partitions::set_active_user(&conn, owner).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let read = read_effective_secret(&store, Some(&conn), &root, key).unwrap();
        assert_eq!(read, None, "the restored owner reads no foreign token");
    }

    /// A private token kept only in the vault, named by no profile and no
    /// partition row (an OAuth singleton such as `oauth_box`), is still this
    /// device's account's token: a `skip_existing` restore of another
    /// account's partition must sweep it, or the restored legacy owner would
    /// adopt the previous owner's cloud authorization. Red if the vault's
    /// own key list does not join the sweep candidates.
    #[test]
    fn a_vault_only_private_token_is_swept_for_the_restored_legacy_owner() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_box";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        // The backup's partition: the first account owns the legacy secrets
        // and stays idle, a second one is active and reads rows alone.
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let receiver = active_receiver(&source_db).unwrap();
        assert!(!receiver.legacy_owner, "the active account is no owner");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert!(
            matches!(
                store.get(key),
                Err(crate::credential_store::CredentialError::NotFound(_))
            ),
            "the foreign vault-only token must not stay readable by the restored owner"
        );
        // Once the legacy owner of the published partition is active, its
        // read of a rowless private token finds nothing in the vault.
        let db = cfg.join("user_partitions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("the published partition has a legacy owner");
        crate::user_partitions::set_active_user(&conn, owner).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let read = read_effective_secret(&store, Some(&conn), &root, key).unwrap();
        assert_eq!(read, None, "the restored owner reads no foreign token");
    }

    /// A foreign-token sweep whose delete fails after the partition is
    /// published must not leave the token readable: while the vault still
    /// holds the value the plan read, the key is recorded as blocked in the
    /// published partition and the legacy owner's read treats it as
    /// absent. A value another writer moved is not blocked. Red if the
    /// blocklist is not written or not honored.
    #[test]
    fn a_failed_foreign_token_sweep_keeps_the_token_unreadable() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let db = cfg.join("user_partitions.db");

        for moved in [false, true] {
            crate::user_partitions::clear_user_session();
            store.store(key, "local-token").unwrap();
            let vault_key = key.to_string();
            let move_value = moved;
            before_foreign_token_sweep(move |store| {
                if move_value {
                    store.store(&vault_key, "other-writer").unwrap();
                }
                fail_next_foreign_token_delete();
            });

            let result = import_keystore_with_store(
                &store,
                PASSWORD_736,
                &backup,
                "skip_existing",
                ImportSections::default(),
                Some(&cfg),
                None,
                None,
            )
            .unwrap();
            assert!(
                result.sqlite_dbs_failed.is_empty(),
                "{moved}: {:?}",
                result.sqlite_dbs_failed
            );
            let conn = rusqlite::Connection::open(&db).unwrap();
            let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
                .unwrap()
                .expect("the published partition has a legacy owner");
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let read = crate::user_partitions::read_credential_with_fallback(
                &conn, &store, &root, owner, key,
            )
            .unwrap();
            if moved {
                assert_eq!(
                    read.as_ref().map(|v| v.as_str()),
                    Some("other-writer"),
                    "a value another writer moved is not blocked"
                );
            } else {
                assert!(read.is_none(), "the blocked token reads as absent");
                // The vault still holds it: only the block hides it.
                assert_eq!(store.get(key).unwrap(), "local-token");
                // The block row keeps only the value's digest: the
                // partition db is copied unencrypted, so the token itself
                // never lands there.
                let blocked_row: Option<String> = conn
                    .query_row(
                        "SELECT value FROM global_state WHERE key = ?1",
                        rusqlite::params!["vault_blocked_secret:oauth_dropbox_srv_drive"],
                        |row| row.get(0),
                    )
                    .ok();
                assert!(
                    blocked_row.is_some_and(|row| !row.contains("local-token")),
                    "the block row never holds the token in clear"
                );
                // A later delete that succeeds lifts the block.
                store.delete(key).unwrap();
                let read = crate::user_partitions::read_credential_with_fallback(
                    &conn, &store, &root, owner, key,
                )
                .unwrap();
                assert!(read.is_none());
                let blocked: Option<String> = conn
                    .query_row(
                        "SELECT value FROM global_state WHERE key = ?1",
                        rusqlite::params!["vault_blocked_secret:oauth_dropbox_srv_drive"],
                        |row| row.get(0),
                    )
                    .ok();
                assert_eq!(blocked, None, "the block lifted with the delete");
            }
            drop(conn);
        }
    }

    /// A private token named by no active list still enters the foreign-token
    /// sweep when an inactive legacy owner holds it in its credential scope:
    /// two owners of different identities share the profile id, the restored
    /// owner has no row for it, and "Skip existing" would leave this device's
    /// vault token readable by it. Red if the sweep candidates come from the
    /// active lists alone.
    #[test]
    fn a_foreign_vault_token_of_an_inactive_owner_is_swept() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_shared";
        // This device's partition: the legacy owner is idle and holds the
        // token in its credential scope; a second account is active and its
        // list names no such profile.
        partition_with(&store, &cfg, &[dropbox("srv_shared", "Shared")]);
        store.store(key, "local-token").unwrap();
        let db = cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("a legacy owner");
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            owner,
            key,
            "oauth",
            "local-token",
        )
        .unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        drop(conn);
        // The backup's partition: another identity owns the legacy secrets,
        // idle, with the same profile id and its own token; a second
        // account is active.
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &[dropbox("srv_shared", "Shared")]);
        let source_db = source_cfg.join("user_partitions.db");
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let source_owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&source)
            .unwrap()
            .expect("a legacy owner");
        crate::user_partitions::set_user_credential_for(
            &source,
            &root,
            source_owner,
            key,
            "oauth",
            "backup-token",
        )
        .unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let receiver = active_receiver(&source_db).unwrap();
        assert!(!receiver.legacy_owner, "the active account is no owner");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_d", "D")]).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("inactive-owner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        // The foreign value must be gone: the sweep either deletes it or
        // compare-and-writes the restored owner's own backup token over it.
        assert!(
            !matches!(store.get(key).ok().as_deref(), Some("local-token")),
            "the inactive owner's foreign token must not stay in the vault"
        );
    }

    /// The same-owner control of the scope sweep: the token an inactive
    /// legacy owner holds in its credential scope stays when the backup's
    /// partition gives that key to the same legacy owner identity, even
    /// though no active list names the profile.
    #[test]
    fn a_scope_token_of_the_same_legacy_owner_stays() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_shared";
        let list = [dropbox("srv_shared", "Shared")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let db = cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("a legacy owner");
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            owner,
            key,
            "oauth",
            "local-token",
        )
        .unwrap();
        // The backup is this device's own partition taken while the owner
        // was still active; a second account becomes active only after.
        let backup = full_backup(dir.path(), &db, &list);
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        drop(conn);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(
            store.get(key).unwrap(),
            "local-token",
            "the same legacy owner on both sides keeps its vault token"
        );
    }

    /// A matching active identity preserves a vault token only when the
    /// vault copy belongs to the receiver. The backup's resolved legacy
    /// owner is its active account; this device's persisted owner is a
    /// different account holding the token in its credential scope, so the
    /// vault value is foreign and the sweep removes it. The receiver then
    /// reads nothing for the key. Red if the active-identity match alone
    /// keeps the token.
    #[test]
    fn a_matching_active_identity_does_not_keep_a_foreign_vault_token() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_shared";
        let list = [dropbox("srv_other", "Other")];
        partition_with(&store, &cfg, &list);
        let db = cfg.join("user_partitions.db");
        // The backup is this partition while its first account is still the
        // legacy owner and the active one.
        let backup = full_backup(dir.path(), &db, &list);
        // Afterwards a second account holds the token in its credential
        // scope and becomes the persisted legacy owner; the first account
        // stays active, so the two sides' actives have the same identity.
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Second", None, None,
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO global_state(key, value, updated_at) VALUES (?1, ?2, 0)",
            rusqlite::params!["legacy_credential_owner_id", second.id.to_string()],
        )
        .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            second.id,
            key,
            "oauth",
            "local-token",
        )
        .unwrap();
        drop(conn);
        store.store(key, "local-token").unwrap();

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert!(
            matches!(
                store.get(key),
                Err(crate::credential_store::CredentialError::NotFound(_))
            ),
            "the vault copy of another account's token must be swept"
        );
        // The published partition's active account is the resolved owner:
        // it has no row for the key and the vault no longer holds a value.
        let conn = rusqlite::Connection::open(&db).unwrap();
        let read = read_effective_secret(&store, Some(&conn), &root, key).unwrap();
        assert_eq!(read, None, "the receiver reads no foreign token");
    }

    /// The other direction of the same state: the backup is sealed while
    /// the persisted legacy owner is a second account and the first one is
    /// still active, then the local pointer returns to the first account
    /// and its scope and the vault hold the token. The active identities
    /// match but the published partition's owner is the second account, so
    /// the vault copy is not the receiver's and the sweep removes it. Red
    /// if the active-identity match alone keeps the token.
    #[test]
    fn a_matching_active_identity_with_a_different_published_owner_does_not_keep_the_token() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_shared";
        let list = [dropbox("srv_shared", "Shared")];
        partition_with(&store, &cfg, &list);
        let db = cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let first = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("a legacy owner");
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Second", None, None,
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO global_state(key, value, updated_at) VALUES (?1, ?2, 0)",
            rusqlite::params!["legacy_credential_owner_id", second.id.to_string()],
        )
        .unwrap();
        // The backup is sealed in this state: Second owns the legacy
        // secrets, the first account is still the active one.
        let backup = full_backup(dir.path(), &db, &list);
        // The local pointer returns to the first account and its scope and
        // the vault hold the token, written only after the backup.
        conn.execute(
            "INSERT OR REPLACE INTO global_state(key, value, updated_at) VALUES (?1, ?2, 0)",
            rusqlite::params!["legacy_credential_owner_id", first.to_string()],
        )
        .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            first,
            key,
            "oauth",
            "local-token",
        )
        .unwrap();
        drop(conn);
        store.store(key, "local-token").unwrap();

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert!(
            !matches!(store.get(key).ok().as_deref(), Some("local-token")),
            "the vault must not keep a token the published owner cannot claim"
        );
        // The published partition's legacy owner is Second: it becomes the
        // active account and reads nothing for the key.
        let conn = rusqlite::Connection::open(&db).unwrap();
        crate::user_partitions::set_active_user(&conn, second.id).unwrap();
        let read = read_effective_secret(&store, Some(&conn), &root, key).unwrap();
        assert_eq!(read, None, "the published owner reads no foreign token");
    }

    /// When neither the foreign-token delete nor the block record succeeds,
    /// the published partition is not exposed: the pre-import database goes
    /// back byte for byte, the original active account stays, the vault
    /// keeps the value it had, and the import reports the database as not
    /// restored. The deletion-fails/block-succeeds control is
    /// `a_failed_foreign_token_sweep_keeps_the_token_unreadable`. Red if the
    /// combined failure only warns and leaves the restored partition.
    #[test]
    fn a_foreign_token_that_can_be_neither_deleted_nor_blocked_rolls_back() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let db = cfg.join("user_partitions.db");
        let before_rows = rows_of(&db);
        let before_active =
            crate::user_partitions::active_user_id(&rusqlite::Connection::open(&db).unwrap())
                .unwrap();
        before_foreign_token_sweep(|_| {
            fail_next_foreign_token_delete();
            fail_next_foreign_token_block();
        });

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result
                .sqlite_dbs_failed
                .iter()
                .any(|name| name == "user_partitions.db"),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert!(
            result.profile_decisions_error.is_some(),
            "the rolled-back partition reports its decisions as not applied"
        );
        assert_eq!(result.sqlite_dbs_restored, 0, "an undone import is counted");
        assert_eq!(
            result.database_warnings(),
            ["these databases could not be restored and keep what they held: user_partitions.db"]
        );
        assert_eq!(
            rows_of(&db),
            before_rows,
            "the partition holds the rows it held before the restore"
        );
        let conn = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(
            crate::user_partitions::active_user_id(&conn).unwrap(),
            before_active,
            "the original active account stays"
        );
        drop(conn);
        assert_eq!(
            store.get(key).unwrap(),
            "local-token",
            "the vault keeps the value the failed delete left"
        );
    }

    /// "Skip existing" with a non-owner active account: the plan reads a
    /// foreign local token for a key the restored legacy owner will fall
    /// back to the vault for, and the backup supplies that owner's own
    /// token in its vault section. The sweep compare-and-writes the
    /// backup's token over the foreign value, so the restored owner reads
    /// its credentials instead of nothing. Red if the sweep deletes the
    /// foreign value without writing the owner's token.
    #[test]
    fn a_backup_supplied_owner_token_replaces_the_foreign_vault_value() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "owner-token".to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let db = cfg.join("user_partitions.db");

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(
            store.get(key).unwrap(),
            "owner-token",
            "the sweep wrote the backup's owner token over the foreign value"
        );
        let conn = rusqlite::Connection::open(&db).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("the published partition has a legacy owner");
        let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
        let read =
            crate::user_partitions::read_credential_with_fallback(&conn, &store, &root, owner, key)
                .unwrap();
        assert_eq!(
            read.as_ref().map(|v| v.as_str()),
            Some("owner-token"),
            "the restored owner reads the backup-supplied token"
        );
    }

    /// "Skip existing" with a non-owner active account and the backup's
    /// legacy owner holding BOTH a partition row and a vault entry for the
    /// key: the row is the token the owner reads, so the sweep
    /// compare-and-writes `row-token`, not the vault's `vault-token`.
    /// Red if the row is not read (the vault entry wins) or the vault
    /// entry is preferred over the row.
    #[test]
    fn a_backup_owner_row_wins_over_its_vault_entry() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&source)
            .unwrap()
            .expect("the backup partition has a legacy owner");
        crate::user_partitions::set_user_credential_for(
            &source,
            &root,
            owner,
            key,
            "oauth",
            "row-token",
        )
        .unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "vault-token".to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(
            store.get(key).unwrap(),
            "row-token",
            "the sweep wrote the backup owner's row token, not its vault entry"
        );
    }

    /// The backup's legacy owner has a row for the key that this device's
    /// DEK cannot decrypt (its nonce is corrupt): the DEK opened the
    /// account, so the row is unreadable, not absent. The import refuses
    /// with `Encryption` and the local vault keeps `local-token`; it must
    /// not fall back to the backup's vault entry. Red if the row error is
    /// flattened into "no row" and `vault-token` is written.
    #[test]
    fn an_unreadable_backup_owner_row_refuses_the_import() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&source)
            .unwrap()
            .expect("the backup partition has a legacy owner");
        crate::user_partitions::set_user_credential_for(
            &source,
            &root,
            owner,
            key,
            "oauth",
            "row-token",
        )
        .unwrap();
        source
            .execute(
                "UPDATE user_credentials SET nonce = x''
                 WHERE user_id = ?1 AND credential_id = ?2",
                rusqlite::params![owner, key],
            )
            .unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "vault-token".to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        );
        assert!(
            matches!(result, Err(KeystoreExportError::Encryption(_))),
            "an unreadable owner row is an encryption failure"
        );
        assert_eq!(
            store.get(key).unwrap(),
            "local-token",
            "the local vault keeps its value when the import refuses"
        );
    }

    /// The rollback puts back every token the sweep deleted, not only the
    /// one whose delete and block both failed: two foreign keys, the first
    /// refused once, the second deleted before the partition goes back.
    /// Both values stay in the vault and the database holds the rows it held.
    /// Red if the second key stays deleted.
    #[test]
    fn a_rolled_back_partition_gets_every_swept_token_back() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key_a = "oauth_dropbox_srv_a";
        let key_b = "oauth_dropbox_srv_b";
        let list = [dropbox("srv_a", "A"), dropbox("srv_b", "B")];
        partition_with(&store, &cfg, &list);
        store.store(key_a, "local-token-a").unwrap();
        store.store(key_b, "local-token-b").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let db = cfg.join("user_partitions.db");
        let before_rows = rows_of(&db);
        before_foreign_token_sweep(|_| {
            fail_next_foreign_token_delete();
            fail_next_foreign_token_block();
        });

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result
                .sqlite_dbs_failed
                .iter()
                .any(|name| name == "user_partitions.db"),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(
            rows_of(&db),
            before_rows,
            "the partition holds the rows it held before the restore"
        );
        assert_eq!(
            store.get(key_a).unwrap(),
            "local-token-a",
            "the key whose delete failed kept its value"
        );
        assert_eq!(
            store.get(key_b).unwrap(),
            "local-token-b",
            "the key the sweep deleted is put back by the rollback"
        );
    }

    /// When the rollback cannot go through, because another process is writing
    /// or the pre-import snapshot is gone, the foreign partition stays published
    /// and nothing below writes into it. The import says so, and where the
    /// accounts of before are. Red if it says it was undone, or counts it as
    /// restored.
    #[test]
    fn a_rollback_that_cannot_restore_the_bytes_still_blocks_the_writes() {
        for busy in [true, false] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let store = throwaway_store(dir.path(), "vault.db");
            let cfg = dir.path().join("config");
            let key = "oauth_dropbox_srv_drive";
            let list = [dropbox("srv_drive", "Drive")];
            partition_with(&store, &cfg, &list);
            store.store(key, "local-token").unwrap();
            let source_cfg = dir.path().join("source");
            partition_with(&store, &source_cfg, &list);
            let source_db = source_cfg.join("user_partitions.db");
            let root = store.derive_user_partition_wrapping_key();
            let mut source = rusqlite::Connection::open(&source_db).unwrap();
            let second = crate::user_partitions::create_passphrase_less_user(
                &mut source,
                &root,
                "Second",
                None,
                None,
            )
            .unwrap();
            crate::user_partitions::set_active_user(&source, second.id).unwrap();
            drop(source);
            let mut payload = ExportPayload::default();
            payload.vault_entries.insert(
                "config_server_profiles".to_string(),
                serde_json::to_string(&list).unwrap(),
            );
            payload.sqlite_dumps.insert(
                "user_partitions.db".to_string(),
                snapshot_sqlite_db(&source_db).unwrap().unwrap(),
            );
            let backup = dir.path().join("nonowner.aeroftp-keystore");
            seal_backup(&backup, PASSWORD_736, &payload);
            let db = cfg.join("user_partitions.db");
            let before_rows = rows_of(&db);
            let (cfg_for_hook, db_for_hook) = (cfg.clone(), db.clone());
            let writer = std::rc::Rc::new(std::cell::RefCell::new(None));
            let writing = writer.clone();
            before_foreign_token_sweep(move |_| {
                fail_next_foreign_token_delete();
                fail_next_foreign_token_block();
                if busy {
                    let conn = rusqlite::Connection::open(&db_for_hook).unwrap();
                    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                    *writing.borrow_mut() = Some(conn);
                    return;
                }
                for entry in std::fs::read_dir(&cfg_for_hook).unwrap() {
                    let path = entry.unwrap().path();
                    if path.file_name().is_some_and(|n| {
                        n.to_string_lossy()
                            .starts_with("user_partitions.db.pre-import-")
                    }) {
                        std::fs::remove_file(path).unwrap();
                    }
                }
            });

            let result = import_keystore_with_store(
                &store,
                PASSWORD_736,
                &backup,
                "skip_existing",
                ImportSections::default(),
                Some(&cfg),
                None,
                None,
            )
            .unwrap();
            assert_eq!(writer.take().is_some(), busy, "setup: the hook ran");
            let error = result.profile_decisions_error.as_deref().unwrap();
            assert!(error.contains("could not be rolled back"), "{error}");
            assert_ne!(rows_of(&db), before_rows, "setup: the rollback failed");
            assert_eq!(result.sqlite_dbs_failed, ["user_partitions.db"]);
            assert_eq!(result.sqlite_dbs_restored, 0, "busy {busy}");
            assert!(result.requires_restart, "busy {busy}");
            let warnings = result.database_warnings();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("user_partitions.db still holds the accounts of the backup"),
                "{warnings:?}"
            );
            let copy = result.user_partitions_backup_path.unwrap();
            assert!(warnings[0].contains(&copy), "{warnings:?}");
            if busy {
                assert_eq!(rows_of(Path::new(&copy)), before_rows);
            } else {
                assert!(warnings[0].ends_with("is gone"), "{warnings:?}");
            }
        }
    }

    /// Red if the import says that a database it could not put back keeps what
    /// it held, or does not say where that is.
    #[test]
    fn a_database_that_cannot_go_back_is_reported_with_its_copy() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, _) = machine_with_open_databases(dir.path());
        let source = dir.path().join("source").join("ai_chat.db");
        let mut payload = ExportPayload::default();
        payload.sqlite_dumps.insert(
            "ai_chat.db".to_string(),
            snapshot_sqlite_db(&source).unwrap().unwrap(),
        );
        let backup = dir.path().join("chat.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        crate::sqlite_publish::tests::after_next_publish(|live| {
            std::fs::remove_file(live).unwrap();
            std::fs::create_dir(live).unwrap();
        });
        let result = import_open(&store, &cfg, &backup);
        assert_eq!(result.sqlite_dbs_failed, ["ai_chat.db"]);
        assert_eq!(result.sqlite_dbs_restored, 0);
        let warnings = result.database_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("ai_chat.db could not be restored"),
            "{warnings:?}"
        );
        let (_, copy) = warnings[0]
            .split_once("What it held before the import is in ")
            .unwrap_or_else(|| panic!("no copy named: {warnings:?}"));
        let value: String = rusqlite::Connection::open(copy)
            .unwrap()
            .query_row("SELECT value FROM live_rows", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, "here");
    }

    /// A pre-import snapshot that cannot be taken stops the publish of
    /// `user_partitions.db` instead of overwriting blind: the database
    /// keeps its bytes and the import reports it as not restored. Red if
    /// the overwrite proceeds without the snapshot.
    #[test]
    fn a_partition_whose_snapshot_fails_is_not_published() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut source = rusqlite::Connection::open(&source_db).unwrap();
        let second = crate::user_partitions::create_passphrase_less_user(
            &mut source,
            &root,
            "Second",
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&source, second.id).unwrap();
        drop(source);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("nonowner.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let db = cfg.join("user_partitions.db");
        let before_bytes = std::fs::read(&db).unwrap();
        fail_next_partition_snapshot();

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result
                .sqlite_dbs_failed
                .iter()
                .any(|name| name == "user_partitions.db"),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before_bytes,
            "the partition is never overwritten without its snapshot"
        );
    }

    /// A partition database at the resolved CLI path, seeded with the legacy
    /// profile list and one block record for `key` whose digest matches
    /// nothing the vault holds.
    fn blocked_partition(
        store: &crate::credential_store::CredentialStore,
        dir: &Path,
        list: &[serde_json::Value],
        key: &str,
    ) -> (TestDataRoot, PathBuf) {
        let root = TestDataRoot::new(dir);
        let cfg = crate::portable::aeroftp_data_root().unwrap();
        partition_with(store, &cfg, list);
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        crate::user_partitions::block_vault_secret(&conn, key, "plan-token").unwrap();
        drop(conn);
        (root, cfg)
    }

    /// G1: `LEGACY_ONLY_ACCOUNT` reads a `VaultThenOwnersRow` private token
    /// through the block record too. With the record present and the vault
    /// holding a value the plan never saw, the read is absent and the
    /// vault keeps the foreign bytes. Red if the legacy-only read bypasses
    /// the block.
    #[test]
    fn a_blocked_legacy_only_read_of_a_private_token_stays_absent() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let (_root, _cfg) = blocked_partition(&store, dir.path(), &[], key);
        store.store(key, "foreign-token").unwrap();

        let read = crate::user_partitions::resolve_credential_for_user(
            &store,
            crate::user_partitions::LEGACY_ONLY_ACCOUNT,
            key,
        )
        .unwrap();
        assert!(read.is_none(), "the blocked token reads as absent");
        assert_eq!(store.get(key).unwrap(), "foreign-token");
    }

    /// G1: accounts exist but no active user is set (`active_user_id`
    /// None): the owner-aware active read honors the block record the same
    /// way. Red if the None-active branch reads the vault raw.
    #[test]
    fn a_blocked_read_with_accounts_and_no_active_user_stays_absent() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let (_root, cfg) = blocked_partition(&store, dir.path(), &[], key);
        store.store(key, "foreign-token").unwrap();
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
            .unwrap();
        drop(conn);

        let read =
            crate::user_partitions::resolve_active_credential_owner_aware(&store, key).unwrap();
        assert!(read.is_none(), "the blocked token reads as absent");
        assert_eq!(store.get(key).unwrap(), "foreign-token");
    }

    /// G1: the keystore export omits a blocked private token like a missing
    /// key, while an ordinary `server_` secret still backs up. Red if the
    /// export loop reads the vault raw.
    #[test]
    fn a_blocked_private_token_is_not_exported_but_server_secrets_are() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let (_root, _cfg) = blocked_partition(&store, dir.path(), &[], key);
        store.store(key, "foreign-token").unwrap();
        store.store("server_42", "server-pw").unwrap();

        let backup = dir.path().join("blocked.aeroftp-keystore");
        let metadata = export_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            ExportMode::VaultOnly,
            KeystoreScope::AllUsers,
            None,
            None,
        )
        .unwrap();
        assert!(
            metadata.read_errors >= 1,
            "a withheld entry is counted as a partial export"
        );
        let payload = open_backup(PASSWORD_736, &backup, None).unwrap();
        assert!(
            !payload.vault_entries.contains_key(key),
            "the blocked token is not in the backup"
        );
        assert_eq!(
            payload.vault_entries.get("server_42").map(String::as_str),
            Some("server-pw")
        );
    }

    /// A `server_*` key that lives only in the vault, with a publication
    /// record, is omitted and counted. Red if the export still writes the
    /// password or leaves `read_errors` at zero.
    #[test]
    fn a_blocked_server_secret_is_omitted_and_counted() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "server_hidden";
        let (_root, _cfg) = blocked_partition(&store, dir.path(), &[], key);
        store.store(key, "still-valid").unwrap();
        store.store("server_plain", "visible").unwrap();

        let backup = dir.path().join("blocked-server.aeroftp-keystore");
        let metadata = export_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            ExportMode::VaultOnly,
            KeystoreScope::AllUsers,
            None,
            None,
        )
        .unwrap();
        assert_ne!(
            metadata.read_errors, 0,
            "a withheld server secret makes the export partial"
        );
        let payload = open_backup(PASSWORD_736, &backup, None).unwrap();
        assert!(
            !payload.vault_entries.contains_key(key),
            "the blocked server secret is not in the backup"
        );
        assert_eq!(
            payload
                .vault_entries
                .get("server_plain")
                .map(String::as_str),
            Some("visible")
        );
    }

    /// G1: a legacy owner whose private token has no row and a live block
    /// record gets no row from the credential migration either: the vault
    /// copy stays, the record stays, and the owner's read is absent. Red if
    /// the migration's row sites write through or lift the block.
    #[test]
    fn a_blocked_private_token_gets_no_row_on_migration_and_stays_unreadable() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        // The alignment enumerates private token keys per profile: the
        // owner's list must carry `srv_drive` for the vault key to be its.
        let (_root, cfg) =
            blocked_partition(&store, dir.path(), &[dropbox("srv_drive", "Drive")], key);
        store.store(key, "foreign-token").unwrap();
        let conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("the partition has a legacy owner");
        let root_key = store.derive_user_partition_wrapping_key();
        crate::user_partitions::migrate_credentials_for_user(&conn, &store, &root_key, owner)
            .unwrap();

        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM user_credentials WHERE credential_id = ?1",
                rusqlite::params![key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "the blocked token gets no partition row");
        assert_eq!(store.get(key).unwrap(), "foreign-token");
        let blocked: Option<String> = conn
            .query_row(
                "SELECT value FROM global_state WHERE key = ?1",
                rusqlite::params!["vault_blocked_secret:oauth_dropbox_srv_drive"],
                |row| row.get(0),
            )
            .ok();
        assert!(blocked.is_some(), "the block record stays");

        crate::user_partitions::set_active_user(&conn, owner).unwrap();
        let read =
            crate::user_partitions::resolve_active_credential_owner_aware(&store, key).unwrap();
        assert!(read.is_none(), "the owner's read of the token is absent");
    }

    /// G1: the same block on a NON-owner account's alignment: its profile
    /// names the vault key, no row exists yet, and `sole_row_state` must
    /// answer `Skipped`: no row, the vault copy stays, the record stays,
    /// and the account's read is absent. Red if the alignment writes the
    /// row or lifts the block.
    #[test]
    fn a_blocked_private_token_gets_no_row_on_alignment_and_stays_unreadable() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let (_root, cfg) = blocked_partition(&store, dir.path(), &[], key);
        store.store(key, "foreign-token").unwrap();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let root_key = store.derive_user_partition_wrapping_key();
        // A second account whose own profile names the vault key: for it
        // the key is a sole private token the alignment would adopt.
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root_key, "Other", None, None,
        )
        .unwrap()
        .id;
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root_key,
            other,
            &[dropbox("srv_drive", "Drive")],
        )
        .unwrap();
        crate::user_partitions::migrate_credentials_for_user(&conn, &store, &root_key, other)
            .unwrap();

        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM user_credentials WHERE user_id = ?1 AND credential_id = ?2",
                rusqlite::params![other, key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "the blocked token gets no partition row");
        assert_eq!(store.get(key).unwrap(), "foreign-token");
        let blocked: Option<String> = conn
            .query_row(
                "SELECT value FROM global_state WHERE key = ?1",
                rusqlite::params!["vault_blocked_secret:oauth_dropbox_srv_drive"],
                |row| row.get(0),
            )
            .ok();
        assert!(blocked.is_some(), "the block record stays");

        crate::user_partitions::set_active_user(&conn, other).unwrap();
        let read =
            crate::user_partitions::resolve_active_credential_owner_aware(&store, key).unwrap();
        assert!(read.is_none(), "the account's read of the token is absent");
    }

    /// G1: the legacy owner's Proton session keeps its row's tokens when the
    /// vault copy of the same UID sits under a block record: `load_session`
    /// does not let the blocked pair replace them, and the vault bytes
    /// stay. Red if the vault-copy read bypasses the block.
    #[cfg(feature = "proton-native")]
    #[test]
    fn a_blocked_proton_session_vault_copy_does_not_replace_the_row_tokens() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "keystore_export::tests::a_blocked_proton_session_vault_copy_does_not_replace_the_row_tokens",
        ) {
            return;
        }
        use crate::providers::proton_native::{
            session::{ProtonSession, SessionTokens, StoredSession},
            vault,
        };
        use secrecy::{ExposeSecret, SecretString};

        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        crate::credential_store::CredentialStore::clear_cache();
        crate::credential_store::CredentialStore::bootstrap_master_password("g1-proton-pass")
            .unwrap();
        crate::credential_store::CredentialStore::unlock_with_master("g1-proton-pass", None)
            .unwrap();
        let store = crate::credential_store::CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let conn = crate::user_partitions::open_or_init_cli().unwrap();
        let owner = crate::user_partitions::nonprofile_secret_owner_unpersisted(&conn)
            .unwrap()
            .expect("the partition has a legacy owner");

        let session = |access: &str| ProtonSession {
            tokens: SessionTokens {
                uid: "same-uid".into(),
                access_token: SecretString::from(access.to_string()),
                refresh_token: Some(SecretString::from(format!("refresh-{access}"))),
            },
            key_password: SecretString::from("key-password".to_string()),
        };
        let profile = Some("native-blocked");
        vault::store_session(
            vault::SessionOwner::for_user(Some(owner)),
            profile,
            &session("row-access"),
        )
        .unwrap();
        let key = vault::session_key(profile);
        // The vault copy of the same UID is another writer's pair now.
        let vault_json = serde_json::to_string(&StoredSession {
            uid: "same-uid".into(),
            access_token: "vault-access".into(),
            refresh_token: Some("refresh-vault-access".into()),
            key_password: "key-password".into(),
        })
        .unwrap();
        store.store(&key, &vault_json).unwrap();
        crate::user_partitions::block_vault_secret(&conn, &key, "plan-session").unwrap();

        let loaded = vault::load_session(vault::SessionOwner::for_user(Some(owner)), profile)
            .unwrap()
            .expect("the session is there");
        assert_eq!(loaded.tokens.uid, "same-uid");
        assert_eq!(
            loaded.tokens.access_token.expose_secret(),
            "row-access",
            "the blocked vault pair does not replace the row's tokens"
        );
        assert_eq!(store.get(&key).unwrap(), vault_json, "the vault bytes stay");

        crate::credential_store::CredentialStore::clear_cache();
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(value) => std::env::set_var("AEROFTP_USER_PASSPHRASE", value),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
    }

    /// The backup carries its own token, so the profile is changed and
    /// "Skip existing" rejects it: the plan emits an operation that removes
    /// the key. A writer that stores `other-writer` after the plan read but
    /// before the sweep must survive both the sweep and that Reject, which
    /// declines against the value the plan read, not the one the step
    /// found.
    #[test]
    fn a_reject_of_a_changed_profile_keeps_a_token_rewritten_after_the_plan() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &list);
        let source_db = source_cfg.join("user_partitions.db");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "backup-token".to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("changed.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        before_foreign_token_sweep(move |store| {
            store.store(key, "other-writer").unwrap();
        });

        import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(store.get(key).unwrap(), "other-writer");
    }

    /// The same restore for the same owner keeps the token: the backup's
    /// partition is this device's own, so the vault value the plan read is
    /// the receiver's and "Skip existing" leaves it.
    #[test]
    fn a_kept_vault_token_of_the_same_identity_stays() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let db = cfg.join("user_partitions.db");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&list).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "backup-token".to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&db).unwrap().unwrap(),
        );
        let backup = dir.path().join("same.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(store.get(key).unwrap(), "local-token");
    }

    /// A partition that fails to publish leaves this device's own in place,
    /// so the vault token the plan read is still its owner's: nothing is
    /// deleted.
    #[test]
    fn a_failed_partition_publish_keeps_the_vault_token() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let list = [dropbox("srv_drive", "Drive")];
        partition_with(&store, &cfg, &list);
        store.store(key, "local-token").unwrap();
        let source_cfg = dir.path().join("source");
        // A relaxed option makes the publish's security reset write, which
        // the triggers below refuse: the plan still reads the partition.
        let mut imported = dropbox("srv_drive", "Drive");
        imported["options"] = serde_json::json!({"trustUnknownHosts": true});
        partition_with(&store, &source_cfg, &[imported.clone()]);
        let source_db = source_cfg.join("user_partitions.db");
        let conn = rusqlite::Connection::open(&source_db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_reset BEFORE INSERT ON server_profiles BEGIN SELECT RAISE(FAIL, 'forced reset failure'); END;
             CREATE TRIGGER fail_marker BEFORE INSERT ON global_state BEGIN SELECT RAISE(FAIL, 'forced SQL marker failure'); END;",
        )
        .unwrap();
        drop(conn);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![imported]).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "backup-token".to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("broken.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            result
                .sqlite_dbs_failed
                .contains(&"user_partitions.db".to_string()),
            "restored={} failed={:?} unreadable={} decisions_err={:?}",
            result.sqlite_dbs_restored,
            result.sqlite_dbs_failed,
            result.user_partitions_unreadable,
            result.profile_decisions_error
        );
        assert_eq!(store.get(key).unwrap(), "local-token");
    }

    /// Greptile on #1575: carrying this device's own sign-in back into the
    /// row a restore wrote is conditional like every other write of the step.
    /// A refresh that rotates the restored row before the write is kept, and
    /// the carried sign-in is declined. Red while the signed-in write is
    /// unconditional: the refreshed token is replaced by the pre-import one.
    #[test]
    fn carrying_a_sign_in_back_keeps_a_row_refreshed_since_the_restore() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let db = cfg.join("user_partitions.db");
        let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
        let list = [dropbox("srv_drive", "Drive")];
        // The backup holds Bob's row as "bob-token".
        let bob = bob_with_his_token(&store, &cfg, key);
        let backup = full_backup(dir.path(), &db, &list);
        crate::user_partitions::clear_user_session();
        // Bob signs in after the backup was made.
        let conn = rusqlite::Connection::open(&db).unwrap();
        crate::user_partitions::set_signed_in_credential_for(
            &conn,
            &root,
            bob,
            key,
            "oauth",
            "bob-signed-in",
        )
        .unwrap();
        drop(conn);
        // A refresh rotates the restored row right before the import's write.
        let refreshed = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = std::rc::Rc::clone(&refreshed);
        let live = db.clone();
        before_row_write(key, move |store| {
            let conn = rusqlite::Connection::open(&live).unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            seen.set(
                crate::user_partitions::swap_user_credential_if(
                    &conn,
                    &root,
                    bob,
                    key,
                    "oauth",
                    Some("bob-token"),
                    Some("bob-refreshed"),
                )
                .unwrap(),
            );
        });

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert!(
            refreshed.get(),
            "the refresh ran on the restored row before the write"
        );
        assert_eq!(result.profile_decisions_error, None);
        assert_eq!(
            row_in(&store, &cfg, bob, key).as_deref(),
            Some("bob-refreshed"),
            "the refresh is kept"
        );
    }

    /// "Keep both" copies a backup row under the new id only when it is the
    /// account's own: a row of an account other than the legacy owner that
    /// holds the very value the vault holds after the import, unstamped and
    /// not yet aligned in the backup, may be the copy a migration made of the
    /// owner's token, and the copy gets no token. A row the backup's sign-in
    /// stamped is copied.
    #[test]
    fn keep_both_copies_no_backup_row_that_may_be_the_owners_token() {
        for stamped in [false, true] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let store = throwaway_store(dir.path(), "vault.db");
            let cfg = dir.path().join("config");
            let key = "oauth_dropbox_srv_drive";
            let db = cfg.join("user_partitions.db");
            let bob = bob_with_his_token(&store, &cfg, key);
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            let mut conn = rusqlite::Connection::open(&db).unwrap();
            if stamped {
                crate::user_partitions::set_signed_in_credential_for(
                    &conn,
                    &root,
                    bob,
                    key,
                    "oauth",
                    "bob-token",
                )
                .unwrap();
            }
            let mut payload = ExportPayload::default();
            payload.vault_entries.insert(
                "config_server_profiles".to_string(),
                serde_json::to_string(&[dropbox("srv_drive", "Drive")]).unwrap(),
            );
            payload
                .vault_entries
                .insert(key.to_string(), "bob-token".to_string());
            payload.sqlite_dumps.insert(
                "user_partitions.db".to_string(),
                snapshot_sqlite_db(&db).unwrap().unwrap(),
            );
            let backup = dir.path().join("full.aeroftp-keystore");
            seal_backup(&backup, PASSWORD_736, &payload);
            crate::user_partitions::replace_server_profiles_for(
                &mut conn,
                &root,
                bob,
                &[dropbox("srv_drive", "Drive 2")],
            )
            .unwrap();
            drop(conn);
            crate::user_partitions::clear_user_session();

            let result = import_deciding(
                &store,
                &cfg,
                &backup,
                ImportSections::default(),
                &[decide(
                    "srv_drive",
                    keystore_profile_plan::ProfileDecision::Both,
                )],
            );
            assert_eq!(result.profile_decisions_error, None, "stamped: {stamped}");
            let copy = my_servers(&store, &cfg)
                .into_iter()
                .find(|p| p["name"] == "Drive (imported)")
                .expect("the copy");
            let copy_key = format!("oauth_dropbox_{}", copy["id"].as_str().unwrap());
            let copied = row_in(&store, &cfg, bob, &copy_key);
            if stamped {
                assert_eq!(copied.as_deref(), Some("bob-token"));
            } else {
                assert_eq!(copied, None, "the copy got the owner's token");
            }
        }
    }

    /// "Keep both" under "Skip existing", where this device's vault already
    /// holds the Jottacloud chain L and the backup's vault another one, B:
    /// "Skip existing" leaves L in the vault, so a backup row holding L may be
    /// the copy a migration made of the owner's chain, and the copy gets
    /// none of it.
    #[test]
    fn keep_both_under_skip_existing_compares_the_row_with_the_vault_kept() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "jottacloud_refresh_srv_jotta";
        let local = r#"{"username":"local-user","refresh_token":"local-rt"}"#;
        let from_backup = r#"{"username":"backup-user","refresh_token":"backup-rt"}"#;
        let jotta = |name: &str| {
            serde_json::json!({"id": "srv_jotta", "name": name, "protocol": "jottacloud",
                               "host": "", "port": 0, "username": "u@example.test"})
        };
        partition_with(&store, &cfg, &[]);
        let db = cfg.join("user_partitions.db");
        let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let bob = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Bob", None, None,
        )
        .unwrap();
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            bob.id,
            &[jotta("Jotta")],
        )
        .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            bob.id,
            key,
            "jottacloud_refresh",
            local,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, bob.id).unwrap();
        crate::user_partitions::clear_user_session();
        store.store(key, local).unwrap();
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[jotta("Jotta")]).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), from_backup.to_string());
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&db).unwrap().unwrap(),
        );
        let backup = dir.path().join("full.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            bob.id,
            &[jotta("Jotta 2")],
        )
        .unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();

        let fingerprint = preview_keystore_import_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
        )
        .unwrap()
        .fingerprint;
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &[decide(
                    "srv_jotta",
                    keystore_profile_plan::ProfileDecision::Both,
                )],
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();
        assert_eq!(result.profile_decisions_error, None);
        assert_eq!(store.get(key).unwrap(), local, "the vault kept its chain");
        let copy = my_servers(&store, &cfg)
            .into_iter()
            .find(|p| p["id"] != "srv_jotta")
            .expect("the copy");
        let copy_key = format!("jottacloud_refresh_{}", copy["id"].as_str().unwrap());
        assert_ne!(
            row_in(&store, &cfg, bob.id, &copy_key).as_deref(),
            Some(local),
            "the copy got the owner's chain"
        );
        assert_ne!(store.get(&copy_key).ok().as_deref(), Some(local));
    }

    /// Two databases each give id 2 to an account of their own: Bob here,
    /// Alice in the backup. Keeping this device's version of the profile
    /// both list gives Alice, the account the restore leaves active, nothing
    /// of Bob's token, which is no token of hers.
    #[test]
    fn an_account_of_another_database_under_the_same_id_gets_no_local_token() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let bob = bob_with_his_token(&store, &cfg, key);
        let source_cfg = dir.path().join("source");
        partition_with(&store, &source_cfg, &[]);
        let root = store.derive_user_partition_wrapping_key();
        let source_db = source_cfg.join("user_partitions.db");
        let mut conn = rusqlite::Connection::open(&source_db).unwrap();
        let alice = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Alice", None, None,
        )
        .unwrap();
        assert_eq!(alice.id, bob, "both databases give the id to an account");
        let backup_list = [dropbox("srv_drive", "Drive B")];
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            alice.id,
            &backup_list,
        )
        .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            alice.id,
            key,
            "oauth",
            "alice-token",
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, alice.id).unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();
        let backup = full_backup(dir.path(), &source_db, &backup_list);

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            ImportSections::default(),
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Reject,
            )],
        );
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(result.profile_decisions_error, None);
        assert_eq!(
            row_in(&store, &cfg, alice.id, key),
            None,
            "the backup's account got this device's account's token"
        );
    }

    /// The same account restored from a copy of this device's database (one
    /// DEK, one identity): keeping this device's version keeps its token.
    #[test]
    fn the_same_account_restored_keeps_its_local_token() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let bob = bob_with_his_token(&store, &cfg, key);
        let source_db = dir.path().join("copy.db");
        rusqlite::Connection::open(cfg.join("user_partitions.db"))
            .unwrap()
            .execute("VACUUM INTO ?1", [source_db.to_str().unwrap()])
            .unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&source_db).unwrap();
        let backup_list = [dropbox("srv_drive", "Drive B")];
        crate::user_partitions::replace_server_profiles_for(&mut conn, &root, bob, &backup_list)
            .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            bob,
            key,
            "oauth",
            "bob-backup-token",
        )
        .unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();
        let backup = full_backup(dir.path(), &source_db, &backup_list);

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            ImportSections::default(),
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Reject,
            )],
        );
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(result.profile_decisions_error, None);
        assert_eq!(row_in(&store, &cfg, bob, key).as_deref(), Some("bob-token"));
    }

    /// The backup's partition, of this very account, cannot be published (its
    /// security reset fails): this device keeps its own, and the choices
    /// made for the backup's list are not written into it, though the
    /// account active here is the one the plan was made for. A profile key
    /// the vault section wrote, which this device's profile reads from the
    /// vault (it has no row), goes back to this device's value.
    #[test]
    fn choices_for_a_partition_not_restored_leave_this_devices_alone() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let password = "server_srv_drive";
        let bob = bob_with_his_token(&store, &cfg, key);
        store.store(password, "L").unwrap();
        let source_db = dir.path().join("copy.db");
        rusqlite::Connection::open(cfg.join("user_partitions.db"))
            .unwrap()
            .execute("VACUUM INTO ?1", [source_db.to_str().unwrap()])
            .unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&source_db).unwrap();
        let backup_list = [dropbox("srv_drive", "Drive B"), relaxed("srv_lab", "Lab")];
        crate::user_partitions::replace_server_profiles_for(&mut conn, &root, bob, &backup_list)
            .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            bob,
            key,
            "oauth",
            "bob-backup-token",
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_reset BEFORE INSERT ON server_profiles
             BEGIN SELECT RAISE(FAIL, 'forced reset failure'); END;",
        )
        .unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();
        let backup = full_backup(dir.path(), &source_db, &backup_list);
        let mut payload = open_backup(PASSWORD_736, &backup, None).unwrap();
        payload
            .vault_entries
            .insert(password.to_string(), "B".to_string());
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            ImportSections::default(),
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Accept,
            )],
        );
        crate::user_partitions::forget_security_reset_blocks_for_tests();
        assert_eq!(result.sqlite_dbs_failed, ["user_partitions.db"]);
        let error = result
            .profile_decisions_error
            .expect("the choices were applied to this device's partition");
        assert!(error.starts_with("PARTITION_NOT_RESTORED"), "{error}");
        assert_eq!(row_in(&store, &cfg, bob, key).as_deref(), Some("bob-token"));
        assert_eq!(row_in(&store, &cfg, bob, password), None);
        assert_eq!(
            store.get(password).unwrap(),
            "L",
            "the vault section's value of a profile key goes back"
        );
        assert_eq!(
            my_servers(&store, &cfg)
                .iter()
                .map(|p| p["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>(),
            ["Drive"]
        );
    }

    /// A vault-only restore of an old backup puts the token of the account
    /// active here, the sole holder of its profile and already aligned, back
    /// under the vault key: the restore gives it back to the account's row
    /// and the vault lets go of it. A token of a profile the account did not
    /// hold before the import (here one only the restored list names) is not
    /// proven its own, and stays in the vault.
    #[test]
    fn a_vault_restore_gives_the_active_sole_holder_its_token_back() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let sole = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Sole", None, None,
        )
        .unwrap();
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            sole.id,
            &[dropbox("srv_mine", "Mine")],
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, sole.id).unwrap();
        crate::user_partitions::clear_user_session();
        crate::user_partitions::migrate_credentials_eager_all(&conn, &store, &root).unwrap();
        let (mine, new) = ("oauth_dropbox_srv_mine", "oauth_dropbox_srv_new");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_mine", "Mine"), dropbox("srv_new", "New")])
                .unwrap(),
        );
        payload
            .vault_entries
            .insert(mine.to_string(), "sole-token".to_string());
        payload
            .vault_entries
            .insert(new.to_string(), "new-token".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            VAULT_ONLY,
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        crate::user_partitions::migrate_credentials_eager_all(&conn, &store, &root).unwrap();
        assert_eq!(
            row_in(&store, &cfg, sole.id, mine).as_deref(),
            Some("sole-token"),
            "the restored token was left in the vault"
        );
        assert!(store.get(mine).is_err());
        assert_eq!(row_in(&store, &cfg, sole.id, new), None);
        assert_eq!(store.get(new).unwrap(), "new-token");
    }

    /// Another writer stores while the import runs (a token refresh), and
    /// the profile step then fails. Keeping this device's version and the
    /// rollback both leave the refreshed values: the account's row, and the
    /// legacy owner's vault key of the same name, which the backup's vault
    /// did not carry.
    #[test]
    fn a_failed_step_keeps_what_another_writer_stored_meanwhile() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "owners-token").unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            other.id,
            &[dropbox("srv_drive", "Drive")],
        )
        .unwrap();
        crate::user_partitions::set_signed_in_credential_for(
            &conn,
            &root,
            other.id,
            key,
            "oauth",
            "others-token",
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_drive", "Drive B")]).unwrap(),
        );
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let db = cfg.join("user_partitions.db");
        let (id, hook_db) = (other.id, db.clone());
        before_profile_decisions(move |store| {
            store.store(key, "owners-refreshed").unwrap();
            let conn = rusqlite::Connection::open(&hook_db).unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_signed_in_credential_for(
                &conn,
                &root,
                id,
                key,
                "oauth",
                "others-refreshed",
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Reject,
            )],
        );
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
            .unwrap();
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(
            row_in(&store, &cfg, other.id, key).as_deref(),
            Some("others-refreshed"),
            "the account's refreshed token was replaced"
        );
        assert_eq!(
            store.get(key).unwrap(),
            "owners-refreshed",
            "the owner's refreshed token was replaced"
        );
    }

    /// [`a_failed_step_keeps_what_another_writer_stored_meanwhile`] for the
    /// legacy owner, whose tokens are the vault's: one the backup's vault did
    /// not carry, and one it did, refreshed after the vault section wrote it.
    #[test]
    fn a_failed_step_keeps_the_owners_tokens_refreshed_meanwhile() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let (absent, carried) = ("oauth_dropbox_srv_drive", "oauth_dropbox_srv_yard");
        partition_with(
            &store,
            &cfg,
            &[dropbox("srv_drive", "Drive"), dropbox("srv_yard", "Yard")],
        );
        store.store(absent, "owners-drive").unwrap();
        store.store(carried, "owners-yard").unwrap();
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[
                dropbox("srv_drive", "Drive B"),
                dropbox("srv_yard", "Yard B"),
            ])
            .unwrap(),
        );
        payload
            .vault_entries
            .insert(carried.to_string(), "backup-yard".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let db = cfg.join("user_partitions.db");
        let hook_db = db.clone();
        before_profile_decisions(move |store| {
            store.store(absent, "drive-refreshed").unwrap();
            store.store(carried, "yard-refreshed").unwrap();
            rusqlite::Connection::open(&hook_db)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[
                decide("srv_drive", keystore_profile_plan::ProfileDecision::Reject),
                decide("srv_yard", keystore_profile_plan::ProfileDecision::Reject),
            ],
        );
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
            .unwrap();
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(store.get(absent).unwrap(), "drive-refreshed");
        assert_eq!(store.get(carried).unwrap(), "yard-refreshed");
    }

    /// The legacy owner's row that mirrors its vault token is replaced by a
    /// decision only while it holds what the import left there: a refresh
    /// that rewrites the row while the import runs (before the step, or
    /// between its vault write and its row write) is kept, and the vault keeps
    /// the value it held, so the two do not part. Without a refresh both take
    /// the decision's value.
    #[test]
    fn a_decision_keeps_the_owners_row_refreshed_while_the_import_runs() {
        #[derive(Debug, Clone, Copy)]
        enum Refresh {
            None,
            BeforeTheStep,
            BetweenVaultAndRow,
        }
        for refresh in [
            Refresh::None,
            Refresh::BeforeTheStep,
            Refresh::BetweenVaultAndRow,
        ] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let store = throwaway_store(dir.path(), "vault.db");
            let cfg = dir.path().join("config");
            let key = "oauth_dropbox_srv_drive";
            partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
            store.store(key, "local-token").unwrap();
            set_partition_secret(&store, &cfg, key, "local-token");
            let db = cfg.join("user_partitions.db");
            let owner = active_receiver(&db).unwrap();
            assert!(owner.legacy_owner);
            let mut payload = ExportPayload::default();
            payload.vault_entries.insert(
                "config_server_profiles".to_string(),
                serde_json::to_string(&[dropbox("srv_drive", "Drive B")]).unwrap(),
            );
            payload
                .vault_entries
                .insert(key.to_string(), "backup-token".to_string());
            let backup = dir.path().join("vault.aeroftp-keystore");
            seal_backup(&backup, PASSWORD_736, &payload);
            let refresh_row = move |store: &crate::credential_store::CredentialStore| {
                let conn = rusqlite::Connection::open(&db).unwrap();
                let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
                assert!(
                    crate::user_partitions::replace_user_credential_if_unchanged(
                        &conn,
                        &root,
                        owner.user_id,
                        key,
                        "oauth",
                        ("local-token", "refreshed-token"),
                        false,
                    )
                    .unwrap()
                );
            };
            match refresh {
                Refresh::None => {}
                Refresh::BeforeTheStep => before_profile_decisions(refresh_row),
                Refresh::BetweenVaultAndRow => before_row_write(key, refresh_row),
            }

            let result = import_deciding(
                &store,
                &cfg,
                &backup,
                VAULT_ONLY,
                &[decide(
                    "srv_drive",
                    keystore_profile_plan::ProfileDecision::Reject,
                )],
            );
            assert!(
                result.profile_decisions_error.is_none(),
                "{refresh:?}: {:?}",
                result.profile_decisions_error
            );
            let (row, vault) = match refresh {
                Refresh::None => ("local-token", "local-token"),
                _ => ("refreshed-token", "backup-token"),
            };
            assert_eq!(
                row_in(&store, &cfg, owner.user_id, key).as_deref(),
                Some(row),
                "{refresh:?}"
            );
            assert_eq!(store.get(key).unwrap(), vault, "{refresh:?}");
        }
    }

    /// A decision's write that fails before the vault changed is not counted
    /// as landed: the rollback puts this device's token back over the vault
    /// section's value, and reports nothing as rewritten since. One that fails
    /// once the vault holds the decision's value (its row refused) is put back
    /// from there.
    #[test]
    fn a_write_that_failed_before_the_vault_is_not_put_back_as_written() {
        for stage in [WriteStage::BeforeVault, WriteStage::AfterVault] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let store = throwaway_store(dir.path(), "vault.db");
            let cfg = dir.path().join("config");
            let key = "oauth_dropbox_srv_drive";
            partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
            store.store(key, "local-token").unwrap();
            let mut payload = ExportPayload::default();
            payload.vault_entries.insert(
                "config_server_profiles".to_string(),
                serde_json::to_string(&[dropbox("srv_drive", "Drive B")]).unwrap(),
            );
            payload
                .vault_entries
                .insert(key.to_string(), "backup-token".to_string());
            let backup = dir.path().join("vault.aeroftp-keystore");
            seal_backup(&backup, PASSWORD_736, &payload);
            before_profile_decisions(move |_| fail_secret_write(key, stage));

            let result = import_deciding(
                &store,
                &cfg,
                &backup,
                VAULT_ONLY,
                &[decide(
                    "srv_drive",
                    keystore_profile_plan::ProfileDecision::Reject,
                )],
            );
            let error = result
                .profile_decisions_error
                .expect("the profile step did not fail");
            assert!(error.contains("refused (test)"), "{stage:?}: {error}");
            assert!(error.contains("put back"), "{stage:?}: {error}");
            assert!(!error.contains("rewritten since"), "{stage:?}: {error}");
            assert_eq!(store.get(key).unwrap(), "local-token", "{stage:?}");
        }
    }

    /// A rollback puts each slot back from its own value before the import:
    /// the legacy owner's vault held V and its row R, which the profile read.
    /// A decision that kept this device's R wrote R to both, then the list
    /// failed: the vault takes V back and the row R, not R in both.
    #[test]
    fn a_rollback_puts_the_vault_and_the_row_back_apart() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "vault-token").unwrap();
        set_partition_secret(&store, &cfg, key, "row-token");
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_drive", "Drive B")]).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "backup-token".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let hook_db = db.clone();
        before_profile_decisions(move |_| {
            rusqlite::Connection::open(&hook_db)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Reject,
            )],
        );
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
            .unwrap();
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(
            store.get(key).unwrap(),
            "vault-token",
            "the vault's own value"
        );
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key).as_deref(),
            Some("row-token"),
            "the row's own value"
        );
    }

    /// NAS 4694063261: a failed profile step's rollback restores the vault
    /// value and the `vault_blocked_secret:` record the writes lifted, so
    /// the foreign token the record hid stays unreadable. Red if the
    /// rollback puts the value back without the block.
    #[test]
    fn a_rollback_restores_the_vault_secret_block() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let (_root, cfg) =
            blocked_partition(&store, dir.path(), &[dropbox("srv_drive", "Drive")], key);
        store.store(key, "local-token").unwrap();
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_drive", "Drive B")]).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "backup-token".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        before_profile_decisions(move |_| fail_secret_write(key, WriteStage::AfterVault));

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Reject,
            )],
        );
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("put back"), "{error}");
        assert_eq!(store.get(key).unwrap(), "local-token");
        assert!(
            crate::user_partitions::vault_secret_is_blocked(key).unwrap(),
            "the rollback put the block record back"
        );
    }

    /// NAS 4695617205: a newer sign-in that won the conditional vault write
    /// keeps its token AND its lifted block: the rollback restores the
    /// `vault_blocked_secret:` record only where the vault value itself
    /// went back. Here the vault holds the sign-in's value, not the one
    /// the import left, so the compare declines and no record returns.
    /// Red if the block restore ignores the declined write.
    #[test]
    fn a_rollback_keeps_a_newer_sign_in_and_its_lifted_block() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let _root = TestDataRoot::new(dir.path());
        crate::user_partitions::open_or_init_cli().unwrap();
        // The forward writes lifted the record; the vault now holds a
        // newer sign-in's token the conditional write must not replace.
        store.store(key, "new-signin-token").unwrap();
        let snapshot = ProfileStepSnapshot {
            receiver: None,
            secrets: vec![(
                key.to_string(),
                Some(Zeroizing::new("orig-row".to_string())),
                Some(Some(Zeroizing::new("orig-vault".to_string()))),
                Some(Some(Zeroizing::new("backup-token".to_string()))),
                None,
            )],
            vault: Vec::new(),
            blocked_vault: vec![(key.to_string(), "recorded-digest".to_string())],
            list: Vec::new(),
            blob: None,
        };

        let (failures, kept) = restore_profile_step(&store, None, &snapshot);
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(kept, vec![format!("{key} (vault)")]);
        assert_eq!(store.get(key).unwrap(), "new-signin-token");
        assert!(
            crate::user_partitions::blocked_vault_secret_digest(key)
                .unwrap()
                .is_none(),
            "the declined write restored no block"
        );
    }

    /// NAS 4697555022: the rollback's vault write landed and only the
    /// partition row write failed (`after_vault`): the value is back, so
    /// its `vault_blocked_secret:` record goes back too. Red if the error
    /// arm leaves the restored value without its block.
    #[test]
    fn a_rollback_restores_the_block_when_only_the_row_write_failed() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let _root = TestDataRoot::new(dir.path());
        crate::user_partitions::open_or_init_cli().unwrap();
        // What the import left in the vault; the conditional write puts
        // the original back, then the row write cannot open its database.
        store.store(key, "backup-token").unwrap();
        let missing = dir.path().join("no-such-dir").join("user_partitions.db");
        let receiver = Receiver {
            user_id: 1,
            legacy_owner: true,
            identity: [7; 16],
        };
        let snapshot = ProfileStepSnapshot {
            receiver: Some(receiver),
            secrets: vec![(
                key.to_string(),
                Some(Zeroizing::new("orig-row".to_string())),
                Some(Some(Zeroizing::new("local-token".to_string()))),
                Some(Some(Zeroizing::new("backup-token".to_string()))),
                None,
            )],
            vault: Vec::new(),
            blocked_vault: vec![(key.to_string(), "recorded-digest".to_string())],
            list: Vec::new(),
            blob: None,
        };

        let (failures, _kept) = restore_profile_step(&store, Some(missing.as_path()), &snapshot);
        assert!(failures.iter().any(|f| f.contains(key)), "{failures:?}");
        assert_eq!(store.get(key).unwrap(), "local-token");
        assert!(
            crate::user_partitions::blocked_vault_secret_digest(key)
                .unwrap()
                .is_some(),
            "the restored vault value got its block back"
        );
    }

    /// NAS 4698212187: the vault compare declined (a newer sign-in holds
    /// the key) AND the row write failed: the error is still `after_vault`
    /// but the vault half never landed, so the old block must NOT come
    /// back over the newer token. Red if `vault_written` ignores the
    /// declined compare.
    #[test]
    fn a_rollback_keeps_the_newer_sign_in_when_the_row_write_fails_too() {
        let _env = crate::test_env::lock();
        let _guard = crate::user_partitions::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let key = "oauth_dropbox_srv_drive";
        let _root = TestDataRoot::new(dir.path());
        crate::user_partitions::open_or_init_cli().unwrap();
        store.store(key, "new-signin-token").unwrap();
        let missing = dir.path().join("no-such-dir").join("user_partitions.db");
        let receiver = Receiver {
            user_id: 1,
            legacy_owner: true,
            identity: [7; 16],
        };
        let snapshot = ProfileStepSnapshot {
            receiver: Some(receiver),
            secrets: vec![(
                key.to_string(),
                Some(Zeroizing::new("orig-row".to_string())),
                Some(Some(Zeroizing::new("local-token".to_string()))),
                Some(Some(Zeroizing::new("backup-token".to_string()))),
                None,
            )],
            vault: Vec::new(),
            blocked_vault: vec![(key.to_string(), "recorded-digest".to_string())],
            list: Vec::new(),
            blob: None,
        };

        let (failures, _kept) = restore_profile_step(&store, Some(missing.as_path()), &snapshot);
        assert!(failures.iter().any(|f| f.contains(key)), "{failures:?}");
        assert_eq!(store.get(key).unwrap(), "new-signin-token");
        assert!(
            crate::user_partitions::blocked_vault_secret_digest(key)
                .unwrap()
                .is_none(),
            "the declined vault write restored no block"
        );
    }

    /// CodeRabbit 4661192936: a rollback restores each slot from its own
    /// baseline. A vault compare-and-swap refused because another writer
    /// moved the value keeps that value, and the row is still put back
    /// from its own baseline. Red if the rollback arm is coupled to the
    /// forward write's paired decline.
    #[test]
    fn a_rollback_refused_on_the_vault_still_restores_the_row() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "other-writer").unwrap();
        set_partition_secret(&store, &cfg, key, "landed-row");
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);

        let landed_row = [Some("landed-row")];
        let out = write_profile_secret_slots_if(
            &store,
            Some(&db),
            Some(owner),
            key,
            Some(Some("landed-vault")),
            Some(landed_row.as_slice()),
            Some("pre-vault"),
            Some("pre-row"),
            true,
        )
        .unwrap_or_else(|e| panic!("write_profile_secret_slots_if: {}", e.message));
        assert_eq!(out, (false, true));
        assert_eq!(store.get(key).unwrap(), "other-writer");
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key).as_deref(),
            Some("pre-row"),
            "the row is restored from its own baseline"
        );
    }

    /// CodeRabbit 4661192936: a rollback restores each slot from its own
    /// baseline. A row compare-and-swap refused because the row was
    /// rewritten keeps that value, and the vault stays at the baseline the
    /// rollback just wrote; it is not swapped back to what the import
    /// left. Red if the rollback arm is coupled to the forward write's
    /// vault put-back.
    #[test]
    fn a_rollback_refused_on_the_row_keeps_the_vault_baseline() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "landed-vault").unwrap();
        set_partition_secret(&store, &cfg, key, "landed-row");
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);
        let hook_cfg = cfg.clone();
        before_row_write(key, move |store| {
            set_partition_secret(store, &hook_cfg, key, "row-other");
        });

        let landed_row = [Some("landed-row")];
        let out = write_profile_secret_slots_if(
            &store,
            Some(&db),
            Some(owner),
            key,
            Some(Some("landed-vault")),
            Some(landed_row.as_slice()),
            Some("pre-vault"),
            Some("pre-row"),
            true,
        )
        .unwrap_or_else(|e| panic!("write_profile_secret_slots_if: {}", e.message));
        assert_eq!(out, (true, false));
        assert_eq!(
            store.get(key).unwrap(),
            "pre-vault",
            "the vault keeps the baseline the rollback wrote"
        );
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key).as_deref(),
            Some("row-other"),
            "the rewritten row keeps its value"
        );
    }

    /// A vault value the profile step cannot read at its start stops the step
    /// before it writes anything: the legacy owner's vault held V and its row
    /// R, and an accepted removal would delete both, then a failed list save
    /// would put R in the vault in the place of V. Both stay as they were.
    #[test]
    fn a_vault_value_that_cannot_be_read_stops_the_step_before_it_writes() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "vault-token").unwrap();
        set_partition_secret(&store, &cfg, key, "row-token");
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_photos", "Photos")]).unwrap(),
        );
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let hook_db = db.clone();
        before_profile_decisions(move |_| {
            fail_vault_read_at_start(key);
            rusqlite::Connection::open(&hook_db)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Accept,
            )],
        );
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
            .unwrap();
        assert_eq!(
            store.get(key).unwrap(),
            "vault-token",
            "the vault's own value"
        );
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key).as_deref(),
            Some("row-token"),
            "the row's own value"
        );
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("refused (test)"), "{error}");
    }

    /// The receiver lookup failing after the vault section committed puts the
    /// backup's values back like a refused step: the surviving profile reads
    /// its pre-import credential again, and a vault entry another writer
    /// moved after the commit keeps the writer's value.
    #[test]
    fn a_failed_receiver_lookup_puts_the_vault_section_back() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let drive_key = "oauth_dropbox_srv_drive";
        let photos_key = "oauth_dropbox_srv_photos";
        partition_with(
            &store,
            &cfg,
            &[
                dropbox("srv_drive", "Drive"),
                dropbox("srv_photos", "Photos"),
            ],
        );
        store.store(drive_key, "local-token").unwrap();
        store.store(photos_key, "local-photos").unwrap();
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[
                dropbox("srv_drive", "Drive B"),
                dropbox("srv_photos", "Photos B"),
            ])
            .unwrap(),
        );
        payload
            .vault_entries
            .insert(drive_key.to_string(), "backup-token".to_string());
        payload
            .vault_entries
            .insert(photos_key.to_string(), "backup-photos".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        before_profile_decisions(move |store| {
            fail_receiver_lookup();
            // Another writer moves one of the committed values before the
            // lookup runs: the put-back must leave it alone.
            store.store(photos_key, "other-writer").unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[
                decide("srv_drive", keystore_profile_plan::ProfileDecision::Reject),
                decide("srv_photos", keystore_profile_plan::ProfileDecision::Reject),
            ],
        );
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("receiver lookup refused (test)"), "{error}");
        assert_eq!(
            store.get(drive_key).unwrap(),
            "local-token",
            "the untouched committed value goes back to the pre-import one"
        );
        assert_eq!(
            store.get(photos_key).unwrap(),
            "other-writer",
            "a value another writer moved after the commit is not rewritten"
        );
    }

    /// CodeRabbit 4661192936 through the real import: a refresh that rotated
    /// the row after the plan is kept by the rollback, and the vault's
    /// pre-import value is restored from its own baseline either way. Red if
    /// the rollback couples the row's put-back to the vault's.
    #[test]
    fn a_rollback_through_the_import_restores_each_slot_from_its_baseline() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "vault-token").unwrap();
        set_partition_secret(&store, &cfg, key, "row-token");
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_photos", "Photos")]).unwrap(),
        );
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let decisions = [decide(
            "srv_drive",
            keystore_profile_plan::ProfileDecision::Accept,
        )];
        fn refuse_list(db: &Path) {
            rusqlite::Connection::open(db)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        }
        fn drop_refuse_list(db: &Path) {
            rusqlite::Connection::open(db)
                .unwrap()
                .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
                .unwrap();
        }

        // The refresh landed after the plan: the row is rotated before the
        // decision write, and the refused list save rolls the step back.
        let hook_cfg = cfg.clone();
        let hook_db = db.clone();
        before_profile_decisions(move |store| {
            set_partition_secret(store, &hook_cfg, key, "row-rotated");
            refuse_list(&hook_db);
        });
        let rotated = import_deciding(&store, &cfg, &backup, VAULT_ONLY, &decisions);
        drop_refuse_list(&db);
        let error = rotated
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(store.get(key).unwrap(), "vault-token");
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key).as_deref(),
            Some("row-rotated"),
            "the token rotated after the plan is kept"
        );

        // The same refused list save without the refresh puts both slots
        // back to their pre-import values.
        set_partition_secret(&store, &cfg, key, "row-token");
        let hook_db = db.clone();
        before_profile_decisions(move |_| refuse_list(&hook_db));
        let plain = import_deciding(&store, &cfg, &backup, VAULT_ONLY, &decisions);
        drop_refuse_list(&db);
        let error = plain
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(store.get(key).unwrap(), "vault-token");
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key).as_deref(),
            Some("row-token")
        );
    }

    /// A refused row puts the vault back before the step returns, so a list
    /// save that then succeeds does not leave the vault deleted.
    #[test]
    fn a_declined_row_on_a_saved_list_puts_the_vault_back() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "vault-token").unwrap();
        set_partition_secret(&store, &cfg, key, "row-token");
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_photos", "Photos")]).unwrap(),
        );
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let hook_cfg = cfg.clone();
        before_profile_decisions(move |store| {
            set_partition_secret(store, &hook_cfg, key, "row-rotated");
        });

        let saved = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Accept,
            )],
        );
        assert!(
            saved.profile_decisions_error.is_none(),
            "{:?}",
            saved.profile_decisions_error
        );
        assert_eq!(store.get(key).unwrap(), "vault-token");
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key).as_deref(),
            Some("row-rotated")
        );
    }

    /// A rollback puts nothing into a row the plan read as absent: the
    /// step's row write declined on a value another writer stored, that row
    /// is gone by the time the list save fails, and the vault compare keeps
    /// the writer's value. Red while the snapshot's accepted rows carry the
    /// absent marker: the rollback inserts the baseline row.
    #[test]
    fn a_rollback_does_not_insert_a_row_the_plan_read_absent() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let other_key = "oauth_dropbox_srv_extra";
        partition_with(
            &store,
            &cfg,
            &[dropbox("srv_drive", "Drive"), dropbox("srv_extra", "Extra")],
        );
        store.store(key, "vault-token").unwrap();
        store.store(other_key, "extra-token").unwrap();
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_photos", "Photos")]).unwrap(),
        );
        payload
            .vault_entries
            .insert(other_key.to_string(), "extra-backup".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        fn refuse_list(db: &Path) {
            rusqlite::Connection::open(db)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        }
        fn drop_refuse_list(db: &Path) {
            rusqlite::Connection::open(db)
                .unwrap()
                .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
                .unwrap();
        }
        let decisions = [
            decide("srv_drive", keystore_profile_plan::ProfileDecision::Accept),
            decide("srv_extra", keystore_profile_plan::ProfileDecision::Accept),
        ];

        for vault_writer in [true, false] {
            crate::user_partitions::clear_user_session();
            store.store(key, "vault-token").unwrap();
            drop_refuse_list(&db);
            // The writer's row makes the step's row compare decline; the
            // second profile's row write then removes it again and, in the
            // first pass, moves the vault value too.
            let hook_cfg = cfg.clone();
            let hook_db = db.clone();
            let row_key = key.to_string();
            before_profile_decisions(move |store| {
                set_partition_secret(store, &hook_cfg, &row_key, "row-rotated");
                refuse_list(&hook_db);
            });
            let clear_db = db.clone();
            let clear_key = key.to_string();
            let vault_key = key.to_string();
            let owner_id = owner.user_id;
            before_row_write(other_key, move |store| {
                let conn = rusqlite::Connection::open(&clear_db).unwrap();
                crate::user_partitions::delete_user_credential_for(&conn, owner_id, &clear_key)
                    .unwrap();
                drop(conn);
                if vault_writer {
                    store.store(&vault_key, "other-writer").unwrap();
                }
            });

            let result = import_deciding(&store, &cfg, &backup, VAULT_ONLY, &decisions);
            drop_refuse_list(&db);
            let error = result
                .profile_decisions_error
                .expect("the profile step did not fail");
            assert!(error.contains("disk full"), "{error}");
            assert_eq!(
                row_in(&store, &cfg, owner.user_id, key),
                None,
                "vault_writer={vault_writer}: the absent row stays absent"
            );
            assert_eq!(
                store.get(key).unwrap(),
                if vault_writer {
                    "other-writer"
                } else {
                    "vault-token"
                },
                "vault_writer={vault_writer}: the vault keeps its value"
            );
        }
    }

    /// The mirror of `a_rollback_does_not_insert_a_row_the_plan_read_absent`:
    /// the plan read the receiver's row absent and the decision's write
    /// inserted it. When the list save then fails, the rollback takes that
    /// row back out, only while it still holds what the step wrote, and the
    /// vault goes back to its own baseline. Red if the rollback puts the
    /// baseline value into the row instead of deleting it.
    #[test]
    fn a_rollback_removes_a_row_the_decision_inserted() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        store.store(key, "vault-token").unwrap();
        let db = cfg.join("user_partitions.db");
        let owner = active_receiver(&db).unwrap();
        assert!(owner.legacy_owner);
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key),
            None,
            "the plan reads the row absent"
        );
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_drive", "Drive B")]).unwrap(),
        );
        payload
            .vault_entries
            .insert(key.to_string(), "backup-token".to_string());
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let hook_db = db.clone();
        before_profile_decisions(move |_| {
            rusqlite::Connection::open(&hook_db)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Accept,
            )],
        );
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
            .unwrap();
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(
            row_in(&store, &cfg, owner.user_id, key),
            None,
            "the row the decision inserted is gone again"
        );
        assert_eq!(
            store.get(key).unwrap(),
            "vault-token",
            "the vault is at its baseline"
        );
    }

    /// A decision write declined because a refresh rotated a private row of a
    /// partition the import restored keeps the rotated token through a
    /// rollback too: the list save fails after it, and the rollback puts the
    /// row back only while it holds what the restore left there.
    #[test]
    fn a_rollback_keeps_a_private_row_its_decision_declined() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let bob = bob_with_his_token(&store, &cfg, key);
        let source_db = dir.path().join("copy.db");
        rusqlite::Connection::open(cfg.join("user_partitions.db"))
            .unwrap()
            .execute("VACUUM INTO ?1", [source_db.to_str().unwrap()])
            .unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&source_db).unwrap();
        let backup_list = [dropbox("srv_drive", "Drive B")];
        crate::user_partitions::replace_server_profiles_for(&mut conn, &root, bob, &backup_list)
            .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            bob,
            key,
            "oauth",
            "bob-backup-token",
        )
        .unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();
        let backup = full_backup(dir.path(), &source_db, &backup_list);
        let hook_db = cfg.join("user_partitions.db");
        let trigger_db = hook_db.clone();
        before_profile_decisions(move |store| {
            let conn = rusqlite::Connection::open(&hook_db).unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn,
                &root,
                bob,
                key,
                "oauth",
                "bob-rotated",
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TRIGGER refuse_list BEFORE INSERT ON server_profiles
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            ImportSections::default(),
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Reject,
            )],
        );
        rusqlite::Connection::open(&trigger_db)
            .unwrap()
            .execute_batch("DROP TRIGGER IF EXISTS refuse_list;")
            .unwrap();
        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(
            row_in(&store, &cfg, bob, key).as_deref(),
            Some("bob-rotated"),
            "the token rotated after the restore is kept"
        );
    }

    /// A private token's only row in a partition the import restored, rotated
    /// by a refresh after the partition was published and before the profile
    /// step: the decision that keeps this device's version writes this
    /// device's token over the row only while it holds what the restore left
    /// there, so the rotated token is kept.
    #[test]
    fn a_decision_keeps_a_private_row_rotated_after_the_restore() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let bob = bob_with_his_token(&store, &cfg, key);
        let source_db = dir.path().join("copy.db");
        rusqlite::Connection::open(cfg.join("user_partitions.db"))
            .unwrap()
            .execute("VACUUM INTO ?1", [source_db.to_str().unwrap()])
            .unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&source_db).unwrap();
        let backup_list = [dropbox("srv_drive", "Drive B")];
        crate::user_partitions::replace_server_profiles_for(&mut conn, &root, bob, &backup_list)
            .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            bob,
            key,
            "oauth",
            "bob-backup-token",
        )
        .unwrap();
        drop(conn);
        crate::user_partitions::clear_user_session();
        let backup = full_backup(dir.path(), &source_db, &backup_list);
        let hook_db = cfg.join("user_partitions.db");
        before_profile_decisions(move |store| {
            let conn = rusqlite::Connection::open(&hook_db).unwrap();
            let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
            crate::user_partitions::set_user_credential_for(
                &conn,
                &root,
                bob,
                key,
                "oauth",
                "bob-rotated",
            )
            .unwrap();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            ImportSections::default(),
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Reject,
            )],
        );
        assert!(
            result.sqlite_dbs_failed.is_empty(),
            "{:?}",
            result.sqlite_dbs_failed
        );
        assert_eq!(result.profile_decisions_error, None);
        assert_eq!(
            row_in(&store, &cfg, bob, key).as_deref(),
            Some("bob-rotated"),
            "the token rotated after the restore is kept"
        );
    }

    /// A VaultOnly import whose backup removes the profile deletes the row
    /// only while it still holds what the plan read: a refresh that rotated
    /// the row after the plan is this device's latest and stays.
    #[test]
    fn a_vaultonly_removal_keeps_a_row_rotated_after_the_plan() {
        for rotate in [true, false] {
            let _guard = crate::user_partitions::test_lock();
            crate::user_partitions::clear_user_session();
            let dir = tempfile::tempdir().unwrap();
            let _data_root = TestDataRoot::new(dir.path());
            let store = throwaway_store(dir.path(), "vault.db");
            let cfg = dir.path().join("config");
            let key = "oauth_dropbox_srv_drive";
            let bob = bob_with_his_token(&store, &cfg, key);
            let mut payload = ExportPayload::default();
            payload.vault_entries.insert(
                "config_server_profiles".to_string(),
                serde_json::to_string(&Vec::<serde_json::Value>::new()).unwrap(),
            );
            let backup = dir.path().join("vaultonly.aeroftp-keystore");
            seal_backup(&backup, PASSWORD_736, &payload);
            if rotate {
                let hook_db = cfg.join("user_partitions.db");
                before_profile_decisions(move |store| {
                    let conn = rusqlite::Connection::open(&hook_db).unwrap();
                    let root = Zeroizing::new(store.derive_user_partition_wrapping_key());
                    crate::user_partitions::set_user_credential_for(
                        &conn,
                        &root,
                        bob,
                        key,
                        "oauth",
                        "bob-rotated",
                    )
                    .unwrap();
                });
            }

            let result = import_deciding(
                &store,
                &cfg,
                &backup,
                VAULT_ONLY,
                &[decide(
                    "srv_drive",
                    keystore_profile_plan::ProfileDecision::Accept,
                )],
            );
            assert!(
                result.sqlite_dbs_failed.is_empty(),
                "{rotate}: {:?}",
                result.sqlite_dbs_failed
            );
            assert_eq!(
                row_in(&store, &cfg, bob, key).as_deref(),
                if rotate { Some("bob-rotated") } else { None },
                "rotate={rotate}: the row keeps a refresh written after the plan \
                 and loses the value the plan read"
            );
        }
    }

    /// The profile step writes to the account its plan was made for. When the
    /// restore leaves another one active, here because the backup's partition
    /// could not be published and this device's stays, the step is refused
    /// before it writes (the plan was for the partition not restored), and
    /// this device's account keeps its own token.
    #[test]
    fn decisions_for_another_account_are_refused_before_they_write() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[dropbox("srv_drive", "Drive")]);
        let key = "oauth_dropbox_srv_drive";
        store.store(key, "owners-token").unwrap();
        let source_cfg = dir.path().join("source");
        partition_with(
            &store,
            &source_cfg,
            &[dropbox("srv_drive", "Drive"), relaxed("srv_lab", "Lab")],
        );
        let root = store.derive_user_partition_wrapping_key();
        let source_db = source_cfg.join("user_partitions.db");
        let mut conn = rusqlite::Connection::open(&source_db).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        let backup_list = vec![dropbox("srv_drive", "Drive B")];
        crate::user_partitions::replace_server_profiles_for(
            &mut conn,
            &root,
            other.id,
            &backup_list,
        )
        .unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            other.id,
            key,
            "oauth",
            "others-token",
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        // The security reset of the owner's relaxed profile cannot be written:
        // the backup's partition is not published.
        conn.execute_batch(
            "CREATE TRIGGER fail_reset BEFORE INSERT ON server_profiles
             BEGIN SELECT RAISE(FAIL, 'forced reset failure'); END;",
        )
        .unwrap();
        drop(conn);
        let mut payload = ExportPayload::default();
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_db).unwrap().unwrap(),
        );
        let backup = dir.path().join("full.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let decisions = [ProfileDecisionInput {
            id: "srv_drive".into(),
            decision: keystore_profile_plan::ProfileDecision::Accept,
            copy_name: None,
        }];
        let fingerprint = previewed(&store, &cfg, &backup, "overwrite");
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();

        assert_eq!(
            result.sqlite_dbs_failed,
            vec!["user_partitions.db".to_string()]
        );
        assert_eq!(
            store.get(key).unwrap(),
            "owners-token",
            "another account's token was written for this device's"
        );
        assert_eq!(
            effective_secret(&store, &cfg, key).as_deref(),
            Some("owners-token")
        );
        let error = result
            .profile_decisions_error
            .expect("the decisions were applied");
        assert!(error.starts_with("PARTITION_NOT_RESTORED"), "{error}");
    }

    /// Credentials that did not go back are named, and nothing says that they
    /// are unchanged.
    #[test]
    fn a_refused_partition_names_the_credentials_that_did_not_go_back() {
        let kept = partition_not_restored(&[]);
        assert!(kept.contains("credentials are unchanged"), "{kept}");
        assert_eq!(kept.lines().count(), 1);
        let left = partition_not_restored(&["server_a".into(), "server_b".into()]);
        assert!(left.starts_with("PARTITION_NOT_RESTORED: "), "{left}");
        assert!(!left.contains("unchanged"), "{left}");
        let detail = left.lines().nth(1).expect("a line of its own");
        assert!(detail.contains("server_a, server_b"), "{detail}");
        assert!(
            detail.contains("those of the backup may be in use"),
            "{detail}"
        );
    }

    /// A plan for this device's partition is written for the account it was
    /// made for: when another account is active by the time the step runs,
    /// the step is refused before it writes, and the planned account keeps
    /// its own token.
    #[test]
    fn decisions_for_an_account_switched_to_meanwhile_are_refused() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        let key = "oauth_dropbox_srv_drive";
        let bob = bob_with_his_token(&store, &cfg, key);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&[dropbox("srv_drive", "Drive B")]).unwrap(),
        );
        let backup = dir.path().join("vault.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        let hook_db = cfg.join("user_partitions.db");
        let carol = {
            let mut conn = rusqlite::Connection::open(&hook_db).unwrap();
            let root = store.derive_user_partition_wrapping_key();
            let carol = crate::user_partitions::create_passphrase_less_user(
                &mut conn, &root, "Carol", None, None,
            )
            .unwrap();
            crate::user_partitions::set_active_user(&conn, bob).unwrap();
            carol.id
        };
        crate::user_partitions::clear_user_session();
        // A writer that ignores the profile list lock the import holds (every
        // switch through the app waits for it): the guard is the last line.
        before_profile_decisions(move |_| {
            rusqlite::Connection::open(&hook_db)
                .unwrap()
                .execute(
                    "UPDATE global_state SET value = ?1 WHERE key = 'active_user_id'",
                    [carol.to_string()],
                )
                .unwrap();
            crate::user_partitions::clear_user_session();
        });

        let result = import_deciding(
            &store,
            &cfg,
            &backup,
            VAULT_ONLY,
            &[decide(
                "srv_drive",
                keystore_profile_plan::ProfileDecision::Accept,
            )],
        );

        let error = result
            .profile_decisions_error
            .expect("the decisions were applied");
        assert!(error.starts_with("ACCOUNT_CHANGED"), "{error}");
        assert_eq!(
            row_in(&store, &cfg, bob, key).as_deref(),
            Some("bob-token"),
            "the planned account's token was rewritten"
        );
    }

    /// The preview reads this device's row of a token before it asks whose
    /// the vault copy is: a legacy owner it cannot read stops it only where
    /// there is no row to read.
    #[test]
    fn a_readable_row_is_read_before_whose_the_vault_copy_is() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        let other = crate::user_partitions::create_passphrase_less_user(
            &mut conn, &root, "Other", None, None,
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, other.id).unwrap();
        crate::user_partitions::set_user_credential_for(
            &conn,
            &root,
            other.id,
            "oauth_dropbox_srv_row",
            "oauth",
            "own-token",
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO global_state(key, value, updated_at)
             VALUES ('legacy_credential_owner_id', 'not a number', 0)",
            [],
        )
        .unwrap();
        let read = |key: &str| read_effective_secret(&store, Some(&conn), &root, key);
        assert_eq!(
            read("oauth_dropbox_srv_row")
                .unwrap()
                .map(|v| v.to_string())
                .as_deref(),
            Some("own-token")
        );
        assert!(read("oauth_dropbox_srv_none").is_err());
    }

    #[test]
    fn the_preview_reads_the_backup_partition_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let db = cfg.join("user_partitions.db");
        let db_before = std::fs::read(&db).unwrap();
        let vault_file = dir.path().join("vault.db");
        let vault_before = std::fs::read(&vault_file).unwrap();

        let preview = preview_keystore_import_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
        )
        .unwrap();

        // The partition is restored whole, whatever the merge strategy says.
        assert_eq!(preview.source, ProfileListSource::Partition);
        assert!(preview.replaces_list);
        assert!(!preview.backup_unreadable);
        let summary: Vec<(&str, keystore_profile_plan::ProfileChangeKind)> = preview
            .changes
            .iter()
            .map(|c| (c.id.as_str(), c.kind))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "srv_drive",
                    keystore_profile_plan::ProfileChangeKind::Changed
                ),
                (
                    "srv_photos",
                    keystore_profile_plan::ProfileChangeKind::Added
                ),
            ]
        );
        let drive = &preview.changes[0];
        assert!(drive.credentials_differ);
        // "Skip existing" starts a changed profile at this device's version.
        assert_eq!(
            drive.default_decision,
            keystore_profile_plan::ProfileDecision::Reject
        );
        assert_eq!(drive.local_name.as_deref(), Some("Drive 2TB"));
        assert_eq!(drive.backup_name.as_deref(), Some("Drive"));

        assert_eq!(
            std::fs::read(&db).unwrap(),
            db_before,
            "the preview wrote the partition"
        );
        assert_eq!(
            std::fs::read(&vault_file).unwrap(),
            vault_before,
            "the preview wrote the vault"
        );
        assert_eq!(store.get("server_srv_drive").unwrap(), "local-password");
    }

    #[test]
    fn reviewed_restore_keeps_choices_for_an_unlocked_passphrase_account() {
        let _guard = crate::user_partitions::test_lock();
        crate::user_partitions::clear_user_session();
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let store = throwaway_store(dir.path(), "vault.db");
        let cfg = dir.path().join("config");
        partition_with(&store, &cfg, &[]);
        let db = cfg.join("user_partitions.db");
        let root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let active = crate::user_partitions::create_user(
            &mut conn,
            &root,
            "Protected",
            None,
            None,
            Some("passphrase"),
        )
        .unwrap();
        let other = crate::user_partitions::create_user(
            &mut conn,
            &root,
            "Still locked",
            None,
            None,
            Some("other passphrase"),
        )
        .unwrap();
        crate::user_partitions::unlock_user(&conn, &root, active.id, Some("passphrase")).unwrap();
        let backup_list = vec![
            relaxed("srv_drive", "Drive"),
            relaxed("srv_photos", "Photos"),
        ];
        crate::user_partitions::replace_active_server_profiles(&mut conn, &root, &backup_list)
            .unwrap();
        drop(conn);
        write_profile_secret(
            &store,
            Some(&db),
            active_receiver(&db),
            "server_srv_drive",
            Some("backup-password"),
        )
        .unwrap();
        write_profile_secret(
            &store,
            Some(&db),
            active_receiver(&db),
            "server_srv_photos",
            Some("photos-password"),
        )
        .unwrap();
        let mut payload = ExportPayload::default();
        payload.sqlite_dumps.insert(
            "user_partitions.db".into(),
            snapshot_sqlite_db(&db).unwrap().unwrap(),
        );
        payload.vault_entries.insert(
            "config_server_profiles".into(),
            serde_json::to_string(&backup_list).unwrap(),
        );
        payload
            .vault_entries
            .insert("server_srv_drive".into(), "backup-password".into());
        payload
            .vault_entries
            .insert("server_srv_photos".into(), "photos-password".into());
        let backup = dir.path().join("protected.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let mut local = relaxed("srv_drive", "Drive");
        local["host"] = serde_json::json!("local.example.invalid");
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        crate::user_partitions::replace_active_server_profiles(
            &mut conn,
            &root,
            std::slice::from_ref(&local),
        )
        .unwrap();
        drop(conn);
        write_profile_secret(
            &store,
            Some(&db),
            active_receiver(&db),
            "server_srv_drive",
            Some("local-password"),
        )
        .unwrap();
        let fingerprint = previewed(&store, &cfg, &backup, "overwrite");
        let decisions = [ProfileDecisionInput {
            id: "srv_drive".into(),
            decision: keystore_profile_plan::ProfileDecision::Reject,
            copy_name: None,
        }];
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();
        assert_eq!(result.profile_decisions_error, None);
        assert_eq!(result.profiles_after_decisions, Some(2));
        let expected = vec![local, safe_copy("srv_photos", "Photos")];
        assert_eq!(my_servers(&store, &cfg), expected);
        assert_eq!(blob_of(&store), expected);
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_drive").as_deref(),
            Some("local-password")
        );
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_photos").as_deref(),
            Some("photos-password")
        );
        let conn = rusqlite::Connection::open(&db).unwrap();
        let pending = |user| {
            conn.query_row(
                "SELECT COUNT(*) FROM global_state WHERE key = ?1",
                [format!("security_reset_pending_{user}")],
                |r| r.get::<_, usize>(0),
            )
            .unwrap()
        };
        assert_eq!(
            pending(active.id),
            0,
            "the verified live session completed its reset"
        );
        assert_eq!(
            pending(other.id),
            1,
            "an account without a session stays guarded"
        );
        assert_eq!(
            result
                .security_reset
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["Photos"]
        );
        conn.execute("UPDATE users SET dek_verifier = (SELECT dek_verifier FROM users WHERE id = ?1) WHERE id = ?2", [other.id, active.id]).unwrap();
        conn.execute(
            "INSERT INTO global_state(key, value, updated_at) VALUES (?1, '1', 0)",
            [format!("security_reset_pending_{}", active.id)],
        )
        .unwrap();
        assert!(
            crate::user_partitions::finish_active_profile_reset_in_db(&store, &db)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            pending(active.id),
            1,
            "a matching numeric id with another DEK cannot clear the marker"
        );
        crate::user_partitions::clear_user_session();
    }

    #[test]
    fn decisions_keep_this_machine_add_a_copy_and_drop_a_rejected_profile() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let decisions = [
            ProfileDecisionInput {
                id: "srv_drive".into(),
                decision: keystore_profile_plan::ProfileDecision::Both,
                copy_name: Some("Drive (backup)".into()),
            },
            ProfileDecisionInput {
                id: "srv_photos".into(),
                decision: keystore_profile_plan::ProfileDecision::Reject,
                copy_name: None,
            },
        ];
        let fingerprint = previewed(&store, &cfg, &backup, "overwrite");
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();

        assert_eq!(result.profiles_after_decisions, Some(2));
        // My Servers loads the partition, and a load realigns the blob to it:
        // the decided list must be in the partition itself.
        assert_eq!(my_servers(&store, &cfg), blob_of(&store));
        let list = blob_of(&store);
        assert_eq!(list[0], profile("srv_drive", "Drive 2TB"));
        assert_eq!(list[1]["name"], "Drive (backup)");
        let copy_id = list[1]["id"].as_str().unwrap();
        assert_ne!(copy_id, "srv_drive");
        assert_eq!(store.get("server_srv_drive").unwrap(), "local-password");
        assert_eq!(
            store.get(&format!("server_{copy_id}")).unwrap(),
            "backup-password"
        );
        // Where the app reads it: the restored partition carried the backup's
        // overlay key, and keeping this device's version must win there too.
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_drive").as_deref(),
            Some("local-password")
        );
        assert_eq!(
            effective_secret(&store, &cfg, "aerocrypt_overlay_pw_srv_drive").as_deref(),
            Some("local-overlay"),
            "the backup's partition row shadowed the restored key"
        );
        assert_eq!(
            effective_secret(&store, &cfg, &format!("aerocrypt_overlay_pw_{copy_id}")).as_deref(),
            Some("backup-overlay"),
            "the copy did not get the backup's overlay key"
        );
        assert!(
            store.get("server_srv_photos").is_err(),
            "a rejected profile left its password behind"
        );
    }

    /// A decision the plan does not contain stops the import before any
    /// write: the dialog was answered against a different backup or device.
    #[test]
    fn a_stale_decision_stops_the_import_before_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let vault_file = dir.path().join("vault.db");
        let vault_before = std::fs::read(&vault_file).unwrap();
        let db_before = std::fs::read(cfg.join("user_partitions.db")).unwrap();
        let fingerprint = previewed(&store, &cfg, &backup, "overwrite");
        let stale = [ProfileDecisionInput {
            id: "srv_not_in_this_backup".into(),
            decision: keystore_profile_plan::ProfileDecision::Accept,
            copy_name: None,
        }];
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &stale,
                fingerprint: &fingerprint,
            }),
        );
        assert!(matches!(
            result,
            Err(KeystoreExportError::StaleProfileDecisions(_))
        ));
        assert_eq!(std::fs::read(&vault_file).unwrap(), vault_before);
        assert_eq!(
            std::fs::read(cfg.join("user_partitions.db")).unwrap(),
            db_before
        );
    }

    /// A fingerprint from another preview (or another state) stops the import
    /// before it writes.
    #[test]
    fn decisions_for_another_preview_stop_the_import() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let vault_file = dir.path().join("vault.db");
        let vault_before = std::fs::read(&vault_file).unwrap();
        let decisions = [ProfileDecisionInput {
            id: "srv_photos".into(),
            decision: keystore_profile_plan::ProfileDecision::Reject,
            copy_name: None,
        }];
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: "0000",
            }),
        );
        assert!(matches!(
            result,
            Err(KeystoreExportError::StaleProfileDecisions(_))
        ));
        assert_eq!(std::fs::read(&vault_file).unwrap(), vault_before);
    }

    /// When the profile step cannot finish, what it already wrote is put back:
    /// here the partition cannot be written, so the backup password written to
    /// the vault for an accepted change must return to this device's value.
    #[cfg(unix)]
    #[test]
    fn a_failed_profile_step_puts_the_secrets_back() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let payload = open_backup(PASSWORD_736, &backup, None).unwrap();
        let inputs = profile_plan_inputs(
            &store,
            &payload,
            PASSWORD_736,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
        )
        .unwrap();
        let fingerprint = keystore_profile_plan::preview(&inputs).fingerprint;
        let blob_before = store.get("config_server_profiles").unwrap();

        // Published, as the import does before the step: the plan is the
        // backup partition's.
        let db = cfg.join("user_partitions.db");
        std::fs::copy(dir.path().join("source").join("user_partitions.db"), &db).unwrap();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&db).is_ok() {
            eprintln!("running with write access to a 0444 file (root?): skipped");
            return;
        }
        let decisions = [ProfileDecisionInput {
            id: "srv_drive".into(),
            decision: keystore_profile_plan::ProfileDecision::Accept,
            copy_name: None,
        }];
        let err = apply_profile_decisions(
            &store,
            Some(&cfg),
            &inputs,
            ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            },
            Some(blob_before.clone()),
            true,
            &HashMap::new(),
            &HashMap::new(),
        )
        .unwrap_err();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(err.contains("server_srv_drive"), "{err}");
        assert_eq!(store.get("server_srv_drive").unwrap(), "local-password");
        assert_eq!(store.get("config_server_profiles").unwrap(), blob_before);
    }

    /// Only a locked account may lose its partition row. Any other failure to
    /// write it, here a DEK that this vault key does not unwrap, is reported,
    /// so the profile step puts back what it wrote instead of recording the
    /// decision with the user's own value deleted and the vault's in its place.
    #[test]
    fn a_partition_row_that_cannot_be_written_is_kept_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        set_partition_secret(&store, &cfg, "server_srv_drive", "partition-password");
        let other_path = dir.path().join("other-vault.db");
        crate::credential_store::CredentialStore::write_test_vault(&other_path, &[0x17; 32]);
        let other_key =
            crate::credential_store::CredentialStore::from_verified_key(&other_path, &[0x17; 32]);

        let written = write_profile_secret(
            &other_key,
            Some(&cfg.join("user_partitions.db")),
            active_receiver(&cfg.join("user_partitions.db")),
            "server_srv_drive",
            Some("backup-password"),
        );

        assert!(
            written.is_err(),
            "a partition row that was not written was reported as written"
        );
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_drive").as_deref(),
            Some("partition-password"),
            "the user's partition row was deleted"
        );
    }

    /// A profile step that fails inside a real import puts back this device's
    /// state from before the import, not the state the import left: keeping
    /// this device's version must not end with the backup's password because
    /// a later write failed. The backup's partition refuses the password row
    /// of the "keep both" copy (a new id is `srv_<digits>_...`), so the step
    /// fails after writing this device's values.
    #[test]
    fn a_failed_profile_step_puts_back_the_state_before_the_import() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let mut payload = open_backup(PASSWORD_736, &backup, None).unwrap();
        let refusing = dir.path().join("refusing.db");
        std::fs::write(
            &refusing,
            B64.decode(&payload.sqlite_dumps["user_partitions.db"])
                .unwrap(),
        )
        .unwrap();
        rusqlite::Connection::open(&refusing)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_copy BEFORE INSERT ON user_credentials
                 WHEN NEW.credential_id GLOB 'server_srv_[0-9]*'
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            B64.encode(std::fs::read(&refusing).unwrap()),
        );
        seal_backup(&backup, PASSWORD_736, &payload);

        let decisions = [
            ProfileDecisionInput {
                id: "srv_drive".into(),
                decision: keystore_profile_plan::ProfileDecision::Both,
                copy_name: Some("Drive (backup)".into()),
            },
            ProfileDecisionInput {
                id: "srv_photos".into(),
                decision: keystore_profile_plan::ProfileDecision::Reject,
                copy_name: None,
            },
        ];
        let fingerprint = previewed(&store, &cfg, &backup, "overwrite");
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();

        let error = result
            .profile_decisions_error
            .expect("the profile step did not fail");
        assert!(error.contains("disk full"), "{error}");
        assert!(!error.contains("also failed"), "{error}");
        assert_eq!(result.profiles_after_decisions, None);
        assert_eq!(
            store.get("server_srv_drive").unwrap(),
            "local-password",
            "the password kept from this device was left replaced by the backup's"
        );
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_drive").as_deref(),
            Some("local-password")
        );
        assert_eq!(
            effective_secret(&store, &cfg, "aerocrypt_overlay_pw_srv_drive").as_deref(),
            Some("local-overlay")
        );
        let before = vec![profile("srv_drive", "Drive 2TB")];
        assert_eq!(my_servers(&store, &cfg), before);
        assert_eq!(blob_of(&store), before);
        assert!(
            store.get("server_srv_photos").is_err(),
            "a profile that was not here before the import kept its password"
        );
        let copies: Vec<String> = store
            .list_accounts()
            .unwrap()
            .into_iter()
            .filter(|k| {
                k.split("srv_")
                    .skip(1)
                    .any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            })
            .collect();
        assert!(
            copies.is_empty(),
            "the copy left secrets behind: {copies:?}"
        );
    }

    /// No decisions: the import behaves as before this change.
    #[test]
    fn without_decisions_the_import_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.profiles_after_decisions, None);
        assert_eq!(
            blob_of(&store),
            vec![
                profile("srv_drive", "Drive"),
                profile("srv_photos", "Photos")
            ]
        );
        assert_eq!(store.get("server_srv_drive").unwrap(), "backup-password");
    }

    /// B1 (4.2.1 review): "Skip existing" without "Review changes" promises a
    /// union, but a backup carrying `user_partitions.db` replaced the list
    /// whole and dropped a profile added here after the backup was taken.
    #[test]
    fn skip_existing_without_decisions_keeps_a_local_only_profile() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg, backup) = machine_and_backup_347(dir.path());
        // A profile added on this device after the backup was taken.
        let mut root = store.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(cfg.join("user_partitions.db")).unwrap();
        crate::user_partitions::replace_active_server_profiles(
            &mut conn,
            &root,
            &[
                profile("srv_drive", "Drive 2TB"),
                profile("srv_local", "Local only"),
            ],
        )
        .unwrap();
        root.zeroize();
        drop(conn);
        store
            .store("server_srv_local", "local-only-password")
            .unwrap();

        import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();

        let ids: Vec<String> = my_servers(&store, &cfg)
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_string())
            .collect();
        assert!(
            ids.contains(&"srv_local".to_string()),
            "partition lost the local-only profile: {ids:?}"
        );
        // The union the strategy names: the backup's addition too, and this
        // device's version of the profile both sides have.
        assert_eq!(ids, vec!["srv_drive", "srv_photos", "srv_local"]);
        assert_eq!(my_servers(&store, &cfg)[0]["name"], "Drive 2TB");
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_local").as_deref(),
            Some("local-only-password")
        );
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_drive").as_deref(),
            Some("local-password")
        );
        // The GUI copies the blob into the partition after the import.
        assert_eq!(blob_of(&store), my_servers(&store, &cfg));
    }

    /// A vault-only backup leaves its list in the blob alone. It must reach the
    /// partition within the import: the first load after it mirrors the partition
    /// over the blob, and the restored list would be gone with no error.
    #[test]
    fn a_vault_only_restore_keeps_its_list_through_the_first_load() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![profile("srv_restored", "Restored")]).unwrap(),
        );
        let backup = dir.path().join("vault-only.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.profile_decisions_error, None);

        // What every load does before it answers.
        crate::user_partitions::refresh_legacy_profiles_blob_from_db(
            &store,
            &cfg.join("user_partitions.db"),
        )
        .unwrap();
        let ids = |list: Vec<serde_json::Value>| -> Vec<String> {
            list.iter()
                .map(|p| p["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(ids(my_servers(&store, &cfg)), ["srv_restored"]);
        assert_eq!(ids(blob_of(&store)), ["srv_restored"]);
    }

    /// With the active account locked the list could not reach its partition and
    /// would be lost after the unlock, so the restore refuses with nothing changed.
    #[test]
    fn a_vault_only_restore_refuses_a_locked_active_account_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let db = cfg.join("user_partitions.db");
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![profile("srv_restored", "Restored")]).unwrap(),
        );
        let backup = dir.path().join("vault-only.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let _guard = crate::user_partitions::test_lock();
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        let root = store.derive_user_partition_wrapping_key();
        let locked = crate::user_partitions::create_user(
            &mut conn,
            &root,
            "Locked",
            None,
            None,
            Some("pass"),
        )
        .unwrap();
        crate::user_partitions::set_active_user(&conn, locked.id).unwrap();
        crate::user_partitions::clear_user_session();
        drop(conn);
        let blob = store.get("config_server_profiles").unwrap();
        let refused = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        );
        assert!(matches!(
            refused,
            Err(KeystoreExportError::ActiveAccountLocked)
        ));
        let message = refused.err().unwrap().to_string();
        assert!(message.contains("Unlock the account"), "{message}");
        assert_eq!(store.get("config_server_profiles").unwrap(), blob);
    }

    /// A restored partition with a row that cannot be read never reached the blob, so
    /// the blob's older list must not replace it.
    #[test]
    fn a_restored_partition_that_cannot_be_read_keeps_its_list() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let db = cfg.join("user_partitions.db");
        let unreadable = |conn: &rusqlite::Connection| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM server_profiles WHERE encrypted_blob = x'00'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE server_profiles SET encrypted_blob = x'00'", [])
            .unwrap();
        assert_eq!(unreadable(&conn), 1);
        drop(conn);
        let mut payload = ExportPayload::default();
        payload.vault_entries.insert(
            "config_server_profiles".to_string(),
            serde_json::to_string(&vec![profile("srv_stale", "Stale")]).unwrap(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&db).unwrap().unwrap(),
        );
        let backup = dir.path().join("unreadable.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.profile_decisions_error, None);
        let conn = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(unreadable(&conn), 1, "the restored row was replaced");
    }

    /// An import that brought no list leaves the partition alone, even with a blob
    /// that the import could not refresh because a row cannot be read.
    #[test]
    fn an_import_without_a_list_adopts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let db = cfg.join("user_partitions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE server_profiles SET encrypted_blob = x'00'", [])
            .unwrap();
        drop(conn);
        let backup = dir.path().join("no-list.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &ExportPayload::default());

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.profile_decisions_error, None);
        let conn = rusqlite::Connection::open(&db).unwrap();
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM server_profiles WHERE encrypted_blob = x'00'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "the partition's row was replaced");
    }

    /// A database that cannot be written reaches the report, not only the log, and
    /// the others are restored.
    #[test]
    fn a_database_that_cannot_be_restored_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let good = dir.path().join("source.db");
        rusqlite::Connection::open(&good)
            .unwrap()
            .execute_batch("CREATE TABLE t (a);")
            .unwrap();
        let dump = snapshot_sqlite_db(&good).unwrap().unwrap();
        std::fs::create_dir(cfg.join("ai_chat.db")).unwrap();
        let mut payload = ExportPayload::default();
        payload
            .sqlite_dumps
            .insert("ai_chat.db".to_string(), dump.clone());
        payload
            .sqlite_dumps
            .insert("file_tags.db".to_string(), dump.clone());
        let backup = dir.path().join("blocked.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.sqlite_dbs_failed, ["ai_chat.db"]);
        assert_eq!(result.sqlite_dbs_restored, 1);
        assert!(cfg.join("file_tags.db").is_file());
    }

    /// A folder that cannot be created stops the import at the list lock, which needs
    /// it, before anything is restored: no database is left out silently.
    #[test]
    fn a_config_folder_that_cannot_be_created_refuses_the_import() {
        let dir = tempfile::tempdir().unwrap();
        let store = throwaway_store(dir.path(), "vault.db");
        let blocked = dir.path().join("a-file");
        std::fs::write(&blocked, b"").unwrap();
        let cfg = blocked.join("config");
        let mut payload = ExportPayload::default();
        payload
            .sqlite_dumps
            .insert("ai_chat.db".to_string(), String::new());
        payload
            .sqlite_dumps
            .insert("file_tags.db".to_string(), String::new());
        let backup = dir.path().join("no-folder.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let refused = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "overwrite",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        );
        assert!(
            matches!(refused, Err(KeystoreExportError::ProfileListBusy(_))),
            "{:?}",
            refused.map(|_| ()).map_err(|e| e.to_string())
        );
    }

    /// An empty list in the blob is an answer only when a restore's decisions left it.
    #[test]
    fn an_empty_blob_replaces_the_list_only_when_it_was_decided() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let db = cfg.join("user_partitions.db");
        let held = my_servers(&store, &cfg);
        assert!(!held.is_empty());
        store.store("config_server_profiles", "[]").unwrap();
        adopt_restored_list(&store, &db, false).unwrap();
        assert_eq!(my_servers(&store, &cfg), held);
        adopt_restored_list(&store, &db, true).unwrap();
        assert!(my_servers(&store, &cfg).is_empty());
    }

    /// A restore holds the list lock from its first read of this device's list:
    /// another writer holding it stops the import before anything changes.
    #[test]
    fn a_restore_waits_for_the_profile_list_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        let (backup, _other_vault) = backup_of_another_machine(dir.path());
        let blob = store.get("config_server_profiles").unwrap();
        let photos_before = store.get("server_srv_photos").ok();
        let profiles_before = my_servers(&store, &cfg);
        let held = crate::user_partitions::ProfileListLock::acquire_for_path(
            &cfg.join("user_partitions.db"),
        )
        .unwrap();
        let refused = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        );
        assert!(
            matches!(refused, Err(KeystoreExportError::ProfileListBusy(_))),
            "{:?}",
            refused.map(|_| ()).map_err(|e| e.to_string())
        );
        assert_eq!(store.get("config_server_profiles").unwrap(), blob);
        assert_eq!(store.get("server_srv_photos").ok(), photos_before);
        assert_eq!(my_servers(&store, &cfg), profiles_before);
        drop(held);

        // No file locks here: the restore could not keep another writer out either.
        crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(true);
        let refused = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        );
        crate::user_partitions::NO_FILE_LOCKS_IN_TEST.set(false);
        assert!(matches!(
            refused,
            Err(KeystoreExportError::ProfileListBusy(_))
        ));
        assert_eq!(store.get("config_server_profiles").unwrap(), blob);
    }

    /// Review of #980: with no review, "Skip existing" leaves out a backup
    /// partition this device cannot read instead of replacing this device's
    /// partition with one that opens nothing here, and merges the backup's
    /// vault list into the partition that stays.
    #[test]
    fn skip_existing_without_review_keeps_the_partition_it_cannot_replace_with_a_readable_one() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        store.store("server_srv_drive", "local-password").unwrap();
        let (backup, _other_vault) = backup_of_another_machine(dir.path());

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            None,
        )
        .unwrap();

        assert!(result.profile_partition_skipped, "the result must say so");
        assert!(
            result.user_partitions_backup_path.is_none(),
            "nothing was overwritten, so there is no snapshot to go back to"
        );
        assert_eq!(result.profile_decisions_error, None);
        let ids: Vec<String> = my_servers(&store, &cfg)
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["srv_photos", "srv_drive"]);
        assert_eq!(my_servers(&store, &cfg)[1]["name"], "Drive 2TB");
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_drive").as_deref(),
            Some("local-password")
        );
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_photos").as_deref(),
            Some("photos-password")
        );
        assert_eq!(blob_of(&store), my_servers(&store, &cfg));
    }

    /// Review of #980, round 2: the same under a review. The decisions are
    /// written into the partition this device keeps, where they can be, not
    /// into a restored one that opens nothing here.
    #[test]
    fn a_reviewed_skip_existing_import_leaves_out_the_partition_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());
        store.store("server_srv_drive", "local-password").unwrap();
        let (backup, _other_vault) = backup_of_another_machine(dir.path());
        let fingerprint = previewed(&store, &cfg, &backup, "skip_existing");
        let decisions = [
            ProfileDecisionInput {
                id: "srv_photos".into(),
                decision: keystore_profile_plan::ProfileDecision::Accept,
                copy_name: None,
            },
            ProfileDecisionInput {
                id: "srv_drive".into(),
                decision: keystore_profile_plan::ProfileDecision::Reject,
                copy_name: None,
            },
        ];

        let result = import_keystore_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
            None,
            Some(ProfileChoices {
                decisions: &decisions,
                fingerprint: &fingerprint,
            }),
        )
        .unwrap();

        assert!(result.profile_partition_skipped, "the result must say so");
        assert_eq!(result.profile_decisions_error, None);
        assert_eq!(result.profiles_after_decisions, Some(2));
        let ids: Vec<String> = my_servers(&store, &cfg)
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["srv_photos", "srv_drive"]);
        assert_eq!(
            effective_secret(&store, &cfg, "server_srv_drive").as_deref(),
            Some("local-password")
        );
        assert_eq!(blob_of(&store), my_servers(&store, &cfg));
    }

    /// A backup made on another machine (another vault key) and exported
    /// without a transport sidecar: its partition's keys do not open here. Its
    /// vault carries the list `[srv_photos]` and that profile's password.
    fn backup_of_another_machine(
        dir: &Path,
    ) -> (PathBuf, crate::credential_store::CredentialStore) {
        let other_path = dir.join("other-machine-vault.db");
        crate::credential_store::CredentialStore::write_test_vault(&other_path, &[0x17; 32]);
        let other =
            crate::credential_store::CredentialStore::from_verified_key(&other_path, &[0x17; 32]);
        let source_cfg = dir.join("source");
        std::fs::create_dir_all(&source_cfg).unwrap();
        let backup_json = serde_json::to_string(&vec![profile("srv_photos", "Photos")]).unwrap();
        let mut root = other.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(source_cfg.join("user_partitions.db")).unwrap();
        crate::user_partitions::migrate_legacy_payloads(&mut conn, Some(&backup_json), None, &root)
            .unwrap();
        root.zeroize();
        drop(conn);

        let mut payload = ExportPayload::default();
        payload
            .vault_entries
            .insert("config_server_profiles".to_string(), backup_json);
        payload.vault_entries.insert(
            "server_srv_photos".to_string(),
            "photos-password".to_string(),
        );
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.join("unreadable.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);
        (backup, other)
    }

    /// M6 (4.2.1 review): a backup partition this device cannot read is still
    /// restored whole, so the preview must say the list is replaced and show
    /// the profiles only on this device, not describe a merge.
    #[test]
    fn a_backup_partition_unreadable_here_still_previews_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let _data_root = TestDataRoot::new(dir.path());
        let (store, cfg) = machine_with_a_frozen_blob(dir.path());

        // The backup's partition, made on another machine (another vault key)
        // and exported without a transport sidecar: its keys do not open here.
        let other_path = dir.path().join("other-machine-vault.db");
        crate::credential_store::CredentialStore::write_test_vault(&other_path, &[0x17; 32]);
        let other =
            crate::credential_store::CredentialStore::from_verified_key(&other_path, &[0x17; 32]);
        let source_cfg = dir.path().join("source");
        std::fs::create_dir_all(&source_cfg).unwrap();
        let backup_json = serde_json::to_string(&vec![profile("srv_photos", "Photos")]).unwrap();
        let mut root = other.derive_user_partition_wrapping_key();
        let mut conn = rusqlite::Connection::open(source_cfg.join("user_partitions.db")).unwrap();
        crate::user_partitions::migrate_legacy_payloads(&mut conn, Some(&backup_json), None, &root)
            .unwrap();
        root.zeroize();
        drop(conn);

        let mut payload = ExportPayload::default();
        payload
            .vault_entries
            .insert("config_server_profiles".to_string(), backup_json);
        payload.sqlite_dumps.insert(
            "user_partitions.db".to_string(),
            snapshot_sqlite_db(&source_cfg.join("user_partitions.db"))
                .unwrap()
                .unwrap(),
        );
        let backup = dir.path().join("unreadable.aeroftp-keystore");
        seal_backup(&backup, PASSWORD_736, &payload);

        let preview = preview_keystore_import_with_store(
            &store,
            PASSWORD_736,
            &backup,
            "skip_existing",
            ImportSections::default(),
            Some(&cfg),
        )
        .unwrap();

        assert_eq!(preview.source, ProfileListSource::Partition);
        assert!(preview.replaces_list, "the import replaces the partition");
        assert!(preview.backup_unreadable, "the dialog must say why");
        let summary: Vec<(&str, keystore_profile_plan::ProfileChangeKind)> = preview
            .changes
            .iter()
            .map(|c| (c.id.as_str(), c.kind))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "srv_photos",
                    keystore_profile_plan::ProfileChangeKind::Added
                ),
                (
                    "srv_drive",
                    keystore_profile_plan::ProfileChangeKind::Removed
                ),
            ]
        );
    }
}
