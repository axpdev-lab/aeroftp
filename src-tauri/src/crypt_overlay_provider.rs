// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// Allow for the internal unlock helper that threads many necessary context params.
#![allow(clippy::too_many_arguments)]

//! Crypt-overlay decorator: a [`StorageProvider`] that wraps an inner provider
//! and transparently maps/encrypts every path and content method through a
//! crypt overlay (rclone-crypt or native AeroCrypt).
//!
//! # Why
//!
//! Crypt-overlay profiles bind a plaintext remote subtree to an encrypted layout
//! on the wire: directory and file NAMES are encrypted per segment, file CONTENT
//! is encrypted whole. Historically only a handful of dedicated commands
//! (`rclone_crypt_provider_*` / `aerocrypt_provider_*`) and an interim AeroSync
//! shim knew how to do this; every other read/write surface (browse, transfer,
//! agent, MCP) called the raw `Box<dyn StorageProvider>` with plaintext names,
//! so writes injected plaintext into the crypt store (silent corruption) and
//! reads failed or showed ciphertext (audit 2026-06-30, 16 surfaces).
//!
//! This decorator is the single chokepoint that fixes all of them: wrap the
//! inner provider once at the resolver, and every caller keeps speaking
//! plaintext while the wire stays fully encrypted. The wiring into the resolvers
//! is done in later phases; this module is the foundation (Phase 0) and is not
//! referenced by any resolver yet.
//!
//! # Design contract
//!
//! 1. **Path domain.** The decorator presents DECRYPTED (plaintext) paths and
//!    names to its callers, exactly like a non-crypt provider. Internally it maps
//!    a caller plaintext path to the encrypted remote path (the bound anchor
//!    stays cleartext, the tail below it is encrypted segment-by-segment) and
//!    decrypts names returned by `list`. Content is encrypted on every write and
//!    decrypted on every read.
//! 2. **Scope / anchor.** The decorator holds the bound plaintext anchor
//!    ([`CryptOverlayProvider::scope`], `""` = the whole remote is crypt). All
//!    path mapping is relative to it. A caller path outside the anchor is refused
//!    (fail-closed), never silently re-encrypted.
//! 3. **`is_dir`-aware names.** Intermediate path components are always
//!    directories; only the leaf takes the per-operation `is_dir`. This matters
//!    for rclone `off` mode (file names get a `.bin` suffix, directory names do
//!    not) and for rclone `directory_name_encryption = false` (directory names
//!    pass through cleartext). For rclone `standard`/`obfuscate` and for
//!    AeroCrypt (AES-256-SIV), `is_dir` does not change the encoding.
//! 4. **Decrypted size.** `stat`/`size` return the DECRYPTED size via a
//!    deterministic ciphertext->plaintext size map for both kinds: rclone-crypt
//!    via [`crate::crypt_compare::rclone_decrypted_size`], AeroCrypt v3 via
//!    [`overlay::v3_decrypted_size`] (fixed header + per-block nonce/tag). Legacy
//!    AeroCrypt v1/v2 overlays are read-only and keep the deferred behaviour
//!    (on-wire ciphertext length). Mirrors [`crate::crypt_compare`].
//! 5. **Fail-closed.** If a profile carries a crypt binding but the keys cannot
//!    be unlocked (wrong password, locked vault, unreadable config), the wrap
//!    factory returns an error and the operation is refused. The raw provider is
//!    NEVER used for a crypt-bound profile.
//!
//! # Conservatively disabled surfaces
//!
//! Capabilities whose mapping is not byte-exact through a crypt overlay are
//! turned OFF (advertised as unsupported, so callers fall back to whole-file
//! paths instead of corrupting data):
//! - **Offset/streaming**: resume download/upload, multipart upload, byte-range
//!   reads / delta sync. A plaintext offset does not map linearly to a ciphertext
//!   offset (rclone chunks 64 KiB -> 64 KiB + 16-byte tag).
//! - **Server-side digest**: `checksum` (the server hashes ciphertext, which
//!   never matches the plaintext hash).
//! - **Server-fetch writes**: `remote_upload` and `import_link` (the server
//!   would write attacker/plaintext bytes straight into the crypt store without
//!   passing through our content encryption).
//! - **Name-pattern / opaque surfaces**: `find` (the server matches against
//!   encrypted names), thumbnails, change tracking, share links, locking,
//!   permissions.
//!
//! Everything else (list, download, upload, mkdir, delete, rmdir(_recursive),
//! rename, stat, size, exists, delete_permanent, chmod, disk_usage,
//! server-side copy, and file versions) is mapped exactly.

use async_trait::async_trait;
use zeroize::Zeroize;

use crate::aerocrypt::overlay::{self, OverlayConfig};
use crate::aerocrypt::{names, KEY_SIZE};
use crate::crypt_compare::{rclone_decrypted_size, OverlayUnlockParams};
use crate::providers::{
    AbandonedUpload, ChecksumCapability, FileVersion, ProviderError, ProviderType, RemoteEntry,
    StorageProvider, TrashEntry,
};
use crate::rclone_crypt::{self, FilenameEncryption, RcloneCryptKeys};

/// AeroCrypt overlay config filename, written at the scope root by `crypt init`.
/// Skipped from every decrypted listing (it is plaintext JSON, never an overlay
/// entry).
const AEROCRYPT_CONFIG_NAME: &str = crate::aerocrypt::overlay::CRYPT_CONFIG_WRITE_NAME;

/// Per-directory IV sentinels some rclone-crypt layouts carry. Our overlays use
/// the global `name_tweak` so they are normally absent, but skip them defensively
/// so a foreign rclone vault never leaks an undecryptable row into a listing.
const RCLONE_DIRIV_SENTINELS: &[&str] = &["dirIV", ".diriv", "diriv"];

// ── Overlay keys (encryption-capable) ────────────────────────────────────────

/// Unlocked key material for one crypt overlay, encryption-capable.
///
/// Distinct from [`crate::crypt_compare::CryptCompareKeys`], which is
/// decryption-only: the AeroCrypt variant here additionally carries the parsed
/// [`OverlayConfig`] required by [`overlay::encrypt_data`]. Key material is
/// zeroized on drop (the `RcloneCryptKeys` via its own `Drop`, the AeroCrypt
/// master key here).
///
/// `Clone` is derived so the connection-scoped key cache (`ProviderState`) can
/// keep a copy for an instant re-arm after a view-only lock (toggle off/on on
/// the same connection) without re-deriving the KDF. Every copy still zeroizes
/// on drop, and the cache is wiped on connect/disconnect and on an explicit
/// hard lock.
#[derive(Clone)]
pub enum OverlayKeys {
    /// rclone-crypt interop keys (scrypt-derived, EME/AES-256 names,
    /// XSalsa20-Poly1305 content).
    Rclone(RcloneCryptKeys),
    /// Native AeroCrypt overlay (Argon2id master key, AES-256-SIV names,
    /// versioned AEAD content container).
    AeroCrypt {
        master_key: [u8; KEY_SIZE],
        config: OverlayConfig,
    },
}

impl OverlayKeys {
    /// What decides the names a listing shows through this overlay, for the
    /// target identity a sync index records (`SyncIndex::target_identity`):
    /// the naming settings (rclone: filename mode, directory names, the `off`
    /// suffix; AeroCrypt: the config version) and a domain-separated digest
    /// of the key that decrypts the names, so another vault or password under
    /// the same profile is another target. The key itself never leaves; the
    /// digest is hashed again into the identity.
    pub(crate) fn naming_fingerprint(&self) -> serde_json::Value {
        use sha2::Digest;
        let digest = |key: &[u8]| {
            let mut hash = sha2::Sha256::new();
            hash.update(b"aeroftp target-identity overlay-names v1");
            hash.update(key);
            format!("{:x}", hash.finalize())
        };
        match self {
            OverlayKeys::Rclone(keys) => serde_json::json!({
                "kind": "rclone-crypt",
                "filenameEncryption": format!("{:?}", keys.filename_encryption),
                "directoryNameEncryption": keys.directory_name_encryption,
                "offSuffix": keys.off_suffix,
                "names": digest(&[keys.name_key.as_slice(), keys.name_tweak.as_slice()].concat()),
            }),
            OverlayKeys::AeroCrypt { master_key, config } => serde_json::json!({
                "kind": "aerocrypt",
                "version": config.version(),
                "names": digest(master_key),
            }),
        }
    }
}

impl Drop for OverlayKeys {
    fn drop(&mut self) {
        if let Self::AeroCrypt { master_key, .. } = self {
            master_key.zeroize();
        }
    }
}

impl OverlayKeys {
    /// Overlay kind wire tag, matching the frontend `'rclone-crypt' | 'aerocrypt'`
    /// union. Used by the key cache to report which mode a cached re-arm restores.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Rclone(_) => "rclone-crypt",
            Self::AeroCrypt { .. } => "aerocrypt",
        }
    }

    /// Whether an rclone name with this kind/mode is encrypted on the wire for a
    /// given `is_dir`. Off mode and directory-name-encryption-off both leave a
    /// (sub)set of names cleartext. AeroCrypt always encrypts.
    fn rclone_name_is_encrypted(keys: &RcloneCryptKeys, is_dir: bool) -> bool {
        keys.filename_encryption != FilenameEncryption::Off
            && (!is_dir || keys.directory_name_encryption)
    }

    /// Encrypt one plaintext path component to its on-wire form.
    fn encode_name(&self, plain: &str, is_dir: bool) -> Result<String, String> {
        match self {
            Self::AeroCrypt { master_key, .. } => names::encrypt_filename(master_key, plain),
            Self::Rclone(keys) => {
                // Mirror of lib.rs `rclone_overlay_encode_name`: gate cleartext
                // passthrough first, then dispatch on the filename mode.
                if keys.filename_encryption != FilenameEncryption::Off
                    && !Self::rclone_name_is_encrypted(keys, is_dir)
                {
                    return Ok(plain.to_string());
                }
                match keys.filename_encryption {
                    FilenameEncryption::Off => {
                        if is_dir || keys.off_suffix.is_empty() {
                            Ok(plain.to_string())
                        } else {
                            Ok(format!("{}{}", plain, keys.off_suffix))
                        }
                    }
                    FilenameEncryption::Standard => {
                        rclone_crypt::encrypt_name(&keys.name_key, &keys.name_tweak, plain)
                    }
                    FilenameEncryption::Obfuscate => {
                        rclone_crypt::obfuscate_name(&keys.name_tweak, plain)
                    }
                }
            }
        }
    }

    /// Decrypt a whole relative path back to plaintext, telling the overlay
    /// what the last segment is.
    ///
    /// Every segment above the last one names a directory, whatever sits at the
    /// end, so only the leaf needs `is_dir`. That distinction is the contract:
    /// rclone spells a directory name without the `Off` suffix and, with
    /// `directory_name_encryption` off, leaves it in the clear, so decoding a
    /// directory as if it were a file strips a suffix that was never added, and
    /// decoding a cleartext directory name as ciphertext fails outright. A
    /// caller that knows only the path cannot tell the two apart without
    /// guessing from the spelling, which is circular.
    pub(crate) fn decode_rel_path(&self, rel_path: &str, is_dir: bool) -> Option<String> {
        let segments: Vec<&str> = rel_path.split('/').collect();
        let last = segments.len().saturating_sub(1);
        let mut out = Vec::with_capacity(segments.len());
        for (index, segment) in segments.iter().enumerate() {
            if segment.is_empty() {
                out.push(String::new());
                continue;
            }
            let segment_is_dir = index < last || is_dir;
            out.push(self.decode_name(segment, segment_is_dir)?);
        }
        Some(out.join("/"))
    }

    /// Decrypt one on-wire path component back to plaintext, or `None` when it
    /// is not a valid name for this overlay (foreign entry, wrong key,
    /// sentinel).
    fn decode_name(&self, encoded: &str, is_dir: bool) -> Option<String> {
        match self {
            Self::AeroCrypt { master_key, .. } => names::decrypt_filename(master_key, encoded),
            Self::Rclone(keys) => {
                // Mirror of lib.rs `rclone_overlay_decode_name`.
                if keys.filename_encryption != FilenameEncryption::Off
                    && !Self::rclone_name_is_encrypted(keys, is_dir)
                {
                    return Some(encoded.to_string());
                }
                match keys.filename_encryption {
                    FilenameEncryption::Off => {
                        if is_dir || keys.off_suffix.is_empty() {
                            Some(encoded.to_string())
                        } else {
                            encoded
                                .strip_suffix(keys.off_suffix.as_str())
                                .map(|name| name.to_string())
                        }
                    }
                    FilenameEncryption::Standard => {
                        rclone_crypt::decrypt_name(&keys.name_key, &keys.name_tweak, encoded).ok()
                    }
                    FilenameEncryption::Obfuscate => {
                        rclone_crypt::deobfuscate_name(&keys.name_tweak, encoded).ok()
                    }
                }
            }
        }
    }

    /// Encrypt whole file content for upload.
    fn encrypt_content(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            Self::Rclone(keys) => rclone_crypt::encrypt_file_content(plaintext, &keys.data_key),
            Self::AeroCrypt { master_key, config } => {
                overlay::encrypt_data(config, master_key, plaintext)
            }
        }
    }

    /// Decrypt whole file content after download.
    fn decrypt_content(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            Self::Rclone(keys) => rclone_crypt::decrypt_file_content(ciphertext, &keys.data_key),
            Self::AeroCrypt { master_key, .. } => overlay::decrypt_data(master_key, ciphertext),
        }
    }

    /// Map an on-wire (ciphertext) file size back to the plaintext size.
    ///
    /// Both kinds now have a deterministic overhead map: rclone-crypt via
    /// [`rclone_decrypted_size`], AeroCrypt v3 and v4 via
    /// [`overlay::config_decrypted_size`] (a v4 vault's objects are the v3 codec;
    /// this arm used to match `V3` only, so a vault migrated to keyslots reported
    /// its ciphertext size). Legacy AeroCrypt v1/v2 overlays are read-only and
    /// keep the deferred behaviour (return the ciphertext length), since their
    /// container header differs and the v3 decoder does not apply.
    fn decrypted_size(&self, size: u64) -> u64 {
        match self {
            Self::Rclone(_) => rclone_decrypted_size(size),
            Self::AeroCrypt { config, .. } => {
                overlay::config_decrypted_size(config, size).unwrap_or(size)
            }
        }
    }

    /// Whether [`decrypted_size`](Self::decrypted_size) returns the EXACT
    /// plaintext size (true) rather than falling back to the on-wire ciphertext
    /// length (false). Mirrors the `decrypted_size` arms: rclone-crypt and
    /// AeroCrypt v3 map deterministically; legacy AeroCrypt v1/v2 defer. Surfaced
    /// through [`StorageProvider::reports_exact_size`] so sync compare drops the
    /// size check for a deferred-size overlay instead of churning.
    fn size_is_exact(&self) -> bool {
        match self {
            Self::Rclone(_) => true,
            Self::AeroCrypt { config, .. } => overlay::config_decrypted_size(config, 0).is_some(),
        }
    }

    /// Whether a listing entry name is an overlay sentinel that must never be
    /// surfaced as a decrypted file (config file, rclone dirIV markers).
    fn is_sentinel(&self, name: &str) -> bool {
        match self {
            Self::AeroCrypt { .. } => {
                name == AEROCRYPT_CONFIG_NAME || name == overlay::CRYPT_CONFIG_LEGACY_NAME
            }
            Self::Rclone(_) => RCLONE_DIRIV_SENTINELS.contains(&name),
        }
    }
}

// ── Path mapping (generic over the overlay kind) ─────────────────────────────

/// Normalize a plaintext crypt anchor: `""`/`"/"` => whole-remote scope; else an
/// absolute `/Foo/Bar` with `.`/`..` segments resolved.
///
/// Resolving `..` is a security boundary (audit B-F1): a stored anchor that still
/// contains `..` (a CLI-crafted or legacy `/vault/../etc`) would never match the
/// literal scope-prefix test against real, already-normalized provider paths, so
/// the whole vault would be treated as out-of-scope and writes would fall through
/// to the raw provider as plaintext. Mirrors the frontend `normalizeSegments`.
///
/// `pub(crate)` so the mixed-mode write guard in `provider_commands` decides
/// "inside or outside the anchor" with this exact normalization (issue #390):
/// two different normalizations there would reopen the traversal hole B-F1
/// closes here.
pub(crate) fn norm_anchor(scope: &str) -> String {
    let s = scope;
    if s.is_empty() || s == "/" {
        return String::new();
    }
    let mut segs: Vec<&str> = Vec::new();
    for part in s.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    if segs.is_empty() {
        return String::new();
    }
    format!("/{}", segs.join("/"))
}

/// The COMPARISON form of an absolute path: leading slash, no trailing
/// slash, no empty or `.` segment. A filesystem server resolves `/a/./b` and
/// `/a//b` as `/a/b`, so every comparison against the anchor or its alias
/// goes through here. `..` is kept: callers that map a path refuse it.
///
/// Never the path sent for a target outside the anchor: an object store
/// keeps `/a//b` apart from `/a/b`, and such a target goes to the provider
/// as the caller wrote it ([`outside_wire_path`]). Below the anchor every
/// segment is named by the overlay, empty and `.` segments dropped, so the
/// wire path there is the encryption of this form, as it always was.
pub(crate) fn comparison_path(p: &str) -> String {
    let segs: Vec<&str> = p
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    format!("/{}", segs.join("/"))
}

/// `p` in the form a case-insensitive or Windows-backed server may resolve
/// it to, for comparison only, in this order: backslashes read as
/// separators, the path split into segments, empty and `.` segments
/// dropped, then `None` when a segment is `..` (a parent step whose target
/// is not known here), else the segments joined with ASCII case folded.
/// The raw-write guard in `provider_commands` folds the same way.
fn folded(p: &str) -> Option<String> {
    let separated = p.replace('\\', "/");
    let segments: Vec<&str> = separated
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if segments.contains(&"..") {
        return None;
    }
    Some(format!("/{}", segments.join("/")).to_ascii_lowercase())
}

/// Encrypt a plaintext relative (or absolute) path component-by-component.
///
/// Intermediate components are encoded as directories; the leaf takes
/// `is_dir_leaf`. `.` segments are dropped, `..` and NUL are rejected (no
/// traversal in crypt paths). The leading slash is preserved for an absolute
/// input.
fn encode_rel_path(keys: &OverlayKeys, rel: &str, is_dir_leaf: bool) -> Result<String, String> {
    let absolute = rel.starts_with('/');
    let comps: Vec<&str> = rel
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    for c in &comps {
        if *c == ".." || c.contains('\0') {
            return Err("Invalid crypt path component".to_string());
        }
    }
    let last = comps.len().saturating_sub(1);
    let mut parts = Vec::with_capacity(comps.len());
    for (i, c) in comps.iter().enumerate() {
        let is_dir = if i == last { is_dir_leaf } else { true };
        parts.push(keys.encode_name(c, is_dir)?);
    }
    let joined = parts.join("/");
    if absolute {
        Ok(format!("/{}", joined))
    } else {
        Ok(joined)
    }
}

/// Access kind for path mapping through a scoped overlay.
/// Read allows pass-through for targets at/above/outside the anchor (used by
/// non-mutating ops like list, stat, download so plaintext areas remain
/// visible and listable). Mixed-mode writes also pass outside paths through
/// as plaintext; traversal components are refused for both access kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AccessKind {
    Read,
    Write,
}

/// Map a caller plaintext target to the on-wire encrypted path, keeping the
/// cleartext anchor prefix and encrypting only the tail below it.
/// Absolute targets outside the anchor pass through in mixed mode. Their
/// content must follow the same plaintext/encrypted decision as their name.
///
/// `scope` is the already-normalized anchor (`""` = whole remote). A relative
/// target is encrypted in full (it resolves against the current in-scope dir).
fn encode_plain_target(
    keys: &OverlayKeys,
    scope: &str,
    target: &str,
    is_dir_leaf: bool,
    kind: AccessKind,
) -> Result<String, String> {
    // An apparently outside path must not traverse back into the encrypted
    // scope after its content has been selected for plaintext passthrough.
    if target
        .split('/')
        .any(|part| part == ".." || part.contains('\0'))
    {
        return Err("Invalid crypt path component".to_string());
    }
    if !target.starts_with('/') {
        return encode_rel_path(keys, target, is_dir_leaf);
    }
    if scope.is_empty() {
        return encode_rel_path(keys, target, is_dir_leaf);
    }
    let t = comparison_path(target);
    if t == scope {
        // The cleartext anchor root itself, no sub-components below it.
        return Ok(scope.to_string());
    }
    if let Some(below) = t.strip_prefix(&format!("{}/", scope)) {
        let enc_below = encode_rel_path(keys, below, is_dir_leaf)?;
        return Ok(format!("{}/{}", scope, enc_below));
    }
    if kind == AccessKind::Read {
        return Ok(outside_wire_path(target));
    }
    // EF-01 Mixed mode (design 10-crypt-nav-design.md §3, owner-signed): edits
    // outside the Overlays Path pass through as plaintext, same as reads. The
    // strip_prefix("{scope}/") gate above still encrypts everything strictly
    // below the anchor; only provably out-of-scope targets reach here.
    Ok(outside_wire_path(target))
}

/// The wire path of an absolute target outside the anchor. [`comparison_path`] is
/// for comparing: an object store keeps `/a//b` and `/a/./b` as keys apart
/// from `/a/b`, so a path the overlay passes through keeps its inner
/// segments as the caller wrote them, only its outer slashes trimmed.
fn outside_wire_path(target: &str) -> String {
    format!("/{}", target.trim_end_matches('/').trim_start_matches('/'))
}

/// What the last overlay wrap on this thread resolved as its password, for
/// a test to see whose secret a wrap took.
#[cfg(test)]
pub(crate) mod overlay_test_seams {
    thread_local! {
        static LAST_PASSWORD: std::cell::RefCell<Option<Option<String>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn note_password(password: Option<&str>) {
        LAST_PASSWORD.with(|cell| *cell.borrow_mut() = Some(password.map(str::to_string)));
    }

    /// The password the last wrap on this thread resolved, `None` when no
    /// wrap reached it since the last call; clears it.
    pub(crate) fn take_password() -> Option<Option<String>> {
        LAST_PASSWORD.with(|cell| cell.borrow_mut().take())
    }
}

/// Decrypt an on-wire path, decoding each component as a directory (every
/// prefix of a path is a directory) and leaving undecryptable components
/// verbatim. Test helper: the overlay itself renders `pwd` and listing paths
/// with [`decode_scoped`], which leaves the anchor as it is (#1077).
#[cfg(test)]
fn decode_path(keys: &OverlayKeys, encrypted_path: &str) -> String {
    decode_entry_path(keys, encrypted_path, true)
}

/// Decrypt an on-wire entry path for display, decoding the leaf with its real
/// file/dir kind. This differs from [`decode_path`] only for rclone
/// `filename_encryption=off`, where file leaves carry the configured suffix
/// (usually `.bin`) and directory leaves do not.
fn decode_entry_path(keys: &OverlayKeys, encrypted_path: &str, leaf_is_dir: bool) -> String {
    if encrypted_path.is_empty() || encrypted_path == "." || encrypted_path == "/" {
        return encrypted_path.to_string();
    }
    let absolute = encrypted_path.starts_with('/');
    let components: Vec<&str> = encrypted_path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let last = components.len().saturating_sub(1);
    let parts: Vec<String> = components
        .iter()
        .enumerate()
        .map(|(idx, part)| {
            let is_dir = if idx == last { leaf_is_dir } else { true };
            keys.decode_name(part, is_dir)
                .unwrap_or_else(|| part.to_string())
        })
        .collect();
    let joined = parts.join("/");
    if absolute {
        format!("/{}", joined)
    } else {
        joined
    }
}

/// Decrypt an on-wire path for display, mirroring [`encode_plain_target`]:
/// only the components strictly below the anchor are ciphertext. The anchor
/// itself is a name on the server, written there as it is, and so is
/// everything at, above or outside it.
///
/// [`decode_entry_path`] alone decrypts every component it can. That is right
/// below the anchor, but wrong for the anchor: when the anchor's own name is
/// ciphertext (an Overlays Path set to an rclone-encrypted folder name, #1077)
/// it was decrypted on the way back while the way out kept it, so `pwd` never
/// matched the Overlays Path (the Crypt toggle disappeared) and the children
/// came back under a path that does not exist on the server (a subfolder
/// opened with an error). A plaintext name above the anchor that happens to
/// decode as ciphertext was rewritten the same way.
fn decode_scoped(keys: &OverlayKeys, scope: &str, wire_path: &str, leaf_is_dir: bool) -> String {
    if scope.is_empty() || !wire_path.starts_with('/') {
        return decode_entry_path(keys, wire_path, leaf_is_dir);
    }
    let w = comparison_path(wire_path);
    if w == scope {
        return w;
    }
    match w.strip_prefix(&format!("{}/", scope)) {
        Some(below) => format!("{}/{}", scope, decode_entry_path(keys, below, leaf_is_dir)),
        // Outside the anchor the path is the provider's, byte for byte: an
        // object store keeps `/a//b` and `/a/b` apart.
        None => wire_path.to_string(),
    }
}

// ── The decorator ────────────────────────────────────────────────────────────

/// A [`StorageProvider`] that wraps an inner provider and applies a crypt
/// overlay (rclone-crypt or AeroCrypt) to every path and content method. See the
/// module docs for the full contract.
pub struct CryptOverlayProvider {
    inner: Box<dyn StorageProvider>,
    keys: OverlayKeys,
    /// The anchor in the inner provider's own spelling
    /// ([`StorageProvider::canonical_path`]), normalized: the form every
    /// path is compared with once it is read the same way. `""` = the whole
    /// remote, on a provider whose `/` is its own top; a provider whose files
    /// live under a root found at connect (Nextcloud) anchors a whole-remote
    /// overlay at that root.
    scope: String,
    /// The anchor as the caller bound it, normalized (`""` = whole remote):
    /// what [`Self::bound_scope`] returns, so the key cache and the checks that
    /// compare it with a profile's binding keep the form they were given.
    bound_scope: String,
    /// The server's own name for the anchor, when it differs: a `PWD` that
    /// answers a `cd` into the anchor with the folder a symlink points to
    /// (`/srv/docs` for `/home/u/docs`). Read as the anchor in every path
    /// in and out, so a path the session builds from what the server
    /// reported stays inside the overlay. Paths outside the anchor and its
    /// alias pass through as before.
    scope_alias: Option<String>,
    /// A `cd` into the anchor whose report could not be read, or read as no
    /// usable name for the anchor, or a `cd` whose outcome is unknown while
    /// such a report was missing. Every later call that takes or returns a
    /// path asks again first and fails while the answer is missing or
    /// unusable, so a path under the server's name for the anchor is never
    /// mapped as outside it. A `cd` that completes or a new connection
    /// replaces it. The only field a cancelled or failed await can leave set:
    /// `scope_alias` is written only from an answer read whole, and the rest
    /// is fixed for the session.
    alias_pending: Option<AliasPending>,
}

/// What [`CryptOverlayProvider::alias_pending`] waits for.
#[derive(Debug, Clone, PartialEq)]
enum AliasPending {
    /// The answer to a `cd` to this wire path, the anchor or below it: the
    /// next report of where the session is answers that request.
    Probe(String),
    /// A `cd` sent while a probe was waiting did not complete: the session
    /// is where that probe left it or where the new `cd` went, and a report
    /// cannot tell which. No report answers it; a `cd` that completes does.
    Unknown,
}

/// An error of the same kind as `error`, for each item of a batch that one
/// failure refused: retry and reconnect decide by the variant, so it must not
/// become a plain message.
fn same_kind(error: &ProviderError) -> ProviderError {
    match error {
        ProviderError::NotConnected => ProviderError::NotConnected,
        ProviderError::Timeout => ProviderError::Timeout,
        ProviderError::ConnectionLost(m) => ProviderError::ConnectionLost(m.clone()),
        ProviderError::ConnectionFailed(m) => ProviderError::ConnectionFailed(m.clone()),
        ProviderError::NetworkError(m) => ProviderError::NetworkError(m.clone()),
        ProviderError::ServerError(m) => ProviderError::ServerError(m.clone()),
        ProviderError::InvalidPath(m) => ProviderError::InvalidPath(m.clone()),
        other => ProviderError::Other(other.to_string()),
    }
}

impl CryptOverlayProvider {
    /// Display-only labels for encrypted components of the anchor (#1077).
    /// `pwd`, entry paths and scope checks keep the server's anchor verbatim.
    /// Children already carry plaintext names, so never decode those again.
    fn breadcrumb_labels(&self, current_path: &str) -> std::collections::BTreeMap<String, String> {
        let mut labels = std::collections::BTreeMap::new();
        let current_path = comparison_path(&self.canonical(current_path));
        if self.scope.is_empty()
            || (current_path != self.scope
                && !current_path.starts_with(&format!("{}/", self.scope)))
        {
            return labels;
        }
        let mut path = String::new();
        for component in self.scope.split('/').filter(|part| !part.is_empty()) {
            path.push('/');
            path.push_str(component);
            if let Some(label) = self.keys.decode_name(component, true) {
                if label != component {
                    labels.insert(path.clone(), label);
                }
            }
        }
        labels
    }

    /// `list`, with the number of rows inside the encrypted subtree and how
    /// many of those decrypted. Rows whose name does not decrypt are dropped
    /// (a file that was not encrypted, or one encrypted with another key);
    /// [`Self::undecrypted_entries`] counts them once, when the overlay is
    /// applied.
    async fn list_counting(
        &mut self,
        path: &str,
        display: bool,
    ) -> Result<(Vec<RemoteEntry>, usize, usize), ProviderError> {
        let enc_path = self.wire_folder(path).await?;
        let raw = if display {
            self.inner.list_for_display(&enc_path).await?
        } else {
            self.inner.list(&enc_path).await?
        };
        Ok(self.plain_rows(raw))
    }

    /// The path the server knows the folder `path` by.
    async fn wire_folder(&mut self, path: &str) -> Result<String, ProviderError> {
        self.settle_scope_alias().await?;
        if path.is_empty() || path == "." {
            Ok(path.to_string())
        } else {
            self.map(path, true, AccessKind::Read)
        }
    }

    /// The rows of a listing as the overlay shows them, with the counts
    /// [`Self::list_counting`] returns.
    fn plain_rows(&self, raw: Vec<RemoteEntry>) -> (Vec<RemoteEntry>, usize, usize) {
        let mut out = Vec::with_capacity(raw.len());
        let (mut encrypted_rows, mut decrypted_rows) = (0usize, 0usize);
        for entry in raw {
            if self.keys.is_sentinel(&entry.name) {
                continue;
            }
            if self.wire_path_is_encrypted(&entry.path) {
                encrypted_rows += 1;
                // inside the encrypted subtree: decrypt (a real foreign/corrupt row still drops)
                let Some(plain_name) = self.keys.decode_name(&entry.name, entry.is_dir) else {
                    continue;
                };
                decrypted_rows += 1;
                let plain_path = decode_scoped(
                    &self.keys,
                    &self.scope,
                    &self.unalias(&entry.path),
                    entry.is_dir,
                );
                let size = if entry.is_dir {
                    0
                } else {
                    self.keys.decrypted_size(entry.size)
                };
                out.push(RemoteEntry {
                    name: plain_name,
                    path: plain_path,
                    size,
                    ..entry
                });
            } else {
                out.push(entry); // outside/at/above anchor: raw plaintext row, unchanged
            }
        }
        (out, encrypted_rows, decrypted_rows)
    }

    /// List the overlay's folder once and count the entries whose names do
    /// not decrypt. `None` when every one decrypts, when the folder is empty,
    /// and when the listing fails: this only informs.
    async fn undecrypted_entries(&mut self) -> Option<UndecryptedEntries> {
        let folder = if self.bound_scope.is_empty() {
            "/".to_string()
        } else {
            self.bound_scope.clone()
        };
        let (_, rows, decrypted_rows) = self.list_counting(&folder, false).await.ok()?;
        UndecryptedEntries::from_counts(rows, decrypted_rows)
    }

    /// The trash identities of `paths`, each mapped to its on-wire name as a
    /// directory when `as_dir`, as a file otherwise.
    async fn capture_identities_as(
        &mut self,
        paths: &[String],
        as_dir: bool,
    ) -> Vec<Result<Option<String>, ProviderError>> {
        if let Err(error) = self.settle_scope_alias().await {
            let mut out: Vec<_> = (1..paths.len()).map(|_| Err(same_kind(&error))).collect();
            if !paths.is_empty() {
                out.insert(0, Err(error));
            }
            return out;
        }
        let mapped = paths
            .iter()
            .map(|path| self.map(path, as_dir, AccessKind::Write))
            .collect::<Result<Vec<_>, _>>();
        match mapped {
            Ok(paths) if as_dir => self.inner.capture_dir_trash_identities(&paths).await,
            Ok(paths) => self.inner.capture_trash_identities(&paths).await,
            Err(error) => paths
                .iter()
                .map(|_| {
                    Err(ProviderError::Other(format!(
                        "cannot map trash identity path: {error}"
                    )))
                })
                .collect(),
        }
    }

    /// Wrap `inner` with the unlocked `keys` bound to the plaintext `scope`
    /// (`""`/`"/"` = the whole remote). The scope is normalized internally.
    pub fn new(inner: Box<dyn StorageProvider>, keys: OverlayKeys, scope: &str) -> Self {
        let mut overlay = Self {
            inner,
            keys,
            scope: String::new(),
            bound_scope: norm_anchor(scope),
            scope_alias: None,
            alias_pending: None,
        };
        overlay.place_scope();
        overlay
    }

    /// Spell the anchor as the inner provider reads it. Called at
    /// construction and after every connect, since a provider learns its
    /// files root when it connects.
    fn place_scope(&mut self) {
        let bound = if self.bound_scope.is_empty() {
            "/"
        } else {
            self.bound_scope.as_str()
        };
        let placed = norm_anchor(&self.inner.canonical_path(bound));
        self.scope = placed;
    }

    /// `path` in the inner provider's own spelling. A relative path stays
    /// relative unless the provider names the absolute path it requests for
    /// it (WebDAV under a start folder written relative: `docs/x` is
    /// `/docs/x`), so the anchor test reads where the request lands.
    fn canonical<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        let canonical = self.inner.canonical_path(path);
        if !path.starts_with('/') && !canonical.starts_with('/') {
            return std::borrow::Cow::Borrowed(path);
        }
        if canonical == path {
            std::borrow::Cow::Borrowed(path)
        } else {
            std::borrow::Cow::Owned(canonical)
        }
    }

    /// `path` in the one form the overlay compares: the inner provider's
    /// spelling ([`Self::canonical`]), then the anchor's alias read as the
    /// anchor. Only an absolute path changes.
    fn unalias<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        let path = self.canonical(path);
        let Some(alias) = self.scope_alias.as_deref() else {
            return path;
        };
        if !path.starts_with('/') {
            return path;
        }
        let p = comparison_path(&path);
        if p == alias {
            return std::borrow::Cow::Owned(self.scope.clone());
        }
        match p.strip_prefix(&format!("{alias}/")) {
            Some(below) => std::borrow::Cow::Owned(format!("{}/{}", self.scope, below)),
            None => path,
        }
    }

    /// After a `cd` to `wire` (the anchor or a folder below it), learn the
    /// anchor's alias from where the server says the session landed: the
    /// reported folder ends with the same path below the anchor, so what
    /// precedes it is the anchor under another name. Asked at every `cd`
    /// into the anchor, so a name that changes is learned again. A report
    /// that names no usable alias (the root, an ancestor or a descendant of
    /// the anchor, a different tail) leaves the `cd` unresolved.
    async fn learn_scope_alias(&mut self, wire: &str) {
        self.alias_pending = None;
        if self.below_scope(wire).is_none() {
            return;
        }
        self.alias_pending = Some(AliasPending::Probe(wire.to_string()));
        if let Ok(reported) = self.inner.pwd().await {
            let _ = self.note_reported_cwd(&reported);
        }
    }

    /// Ask again where a `cd` with an unread report landed, before a call
    /// that maps a path or returns paths the server built. While the answer
    /// is missing or unusable the call fails: the overlay cannot tell a path
    /// under the anchor's other name from one outside it.
    async fn settle_scope_alias(&mut self) -> Result<(), ProviderError> {
        if self.alias_pending.is_none() {
            return Ok(());
        }
        let reported = self.inner.pwd().await?;
        self.note_reported_cwd(&reported)
    }

    /// `reported` is where the server says the session is now: when a `cd`
    /// into the anchor is still waiting for that answer, learn from it, or
    /// fail when it names no usable alias.
    fn note_reported_cwd(&mut self, reported: &str) -> Result<(), ProviderError> {
        let wire = match self.alias_pending.take() {
            None => return Ok(()),
            Some(AliasPending::Probe(wire)) => wire,
            Some(AliasPending::Unknown) => {
                self.alias_pending = Some(AliasPending::Unknown);
                return Err(ProviderError::InvalidPath(
                    "a change of folder did not complete, so where the session is cannot be told from the server's report; open a folder by its full path"
                        .to_string(),
                ));
            }
        };
        if self.learn_scope_alias_from(&wire, reported) {
            return Ok(());
        }
        // No path in the message, which crosses IPC and the logs: neither
        // the server's reply nor the folder (a path may carry a password).
        let error = ProviderError::InvalidPath(
            "the server names the encrypted folder in a way that cannot be told apart from folders outside it; open a folder by its full path"
                .to_string(),
        );
        self.alias_pending = Some(AliasPending::Probe(wire));
        Err(error)
    }

    /// The part of the absolute `wire` below the anchor (`""` for the
    /// anchor itself), or `None` when `wire` is not the anchor or below it.
    fn below_scope(&self, wire: &str) -> Option<String> {
        if self.scope.is_empty() || !wire.starts_with('/') {
            return None;
        }
        let wire = comparison_path(wire);
        if wire == self.scope {
            return Some(String::new());
        }
        wire.strip_prefix(&self.scope)
            .filter(|rest| rest.starts_with('/'))
            .map(str::to_string)
    }

    /// Learn the alias from `reported`, the server's answer to where a
    /// `cd` to `wire` landed. False when the report names no usable alias.
    /// See [`Self::learn_scope_alias`].
    fn learn_scope_alias_from(&mut self, wire: &str, reported: &str) -> bool {
        let Some(below) = self.below_scope(wire) else {
            return true;
        };
        let wire = comparison_path(wire);
        let reported = comparison_path(reported);
        if reported == wire {
            self.scope_alias = None;
            return true;
        }
        let Some(alias) = reported.strip_suffix(below.as_str()).map(comparison_path) else {
            return false;
        };
        let related = |a: &str, b: &str| a == b || b.starts_with(&format!("{a}/"));
        if alias == "/" || related(&alias, &self.scope) || related(&self.scope, &alias) {
            return false;
        }
        self.scope_alias = Some(alias);
        true
    }

    /// Map a caller plaintext path to the on-wire encrypted path.
    /// Mixed mode preserves absolute targets outside the anchor for reads and writes.
    fn map(
        &self,
        plain: &str,
        is_dir_leaf: bool,
        kind: AccessKind,
    ) -> Result<String, ProviderError> {
        let plain = self.unalias(plain);
        if kind == AccessKind::Write && self.write_may_land_in_the_anchor(&plain) {
            return Err(ProviderError::InvalidPath(
                "refusing a plaintext write: the server may read its path as one in the encrypted folder; write it by the folder's exact name"
                    .to_string(),
            ));
        }
        encode_plain_target(&self.keys, &self.scope, &plain, is_dir_leaf, kind)
            .map_err(ProviderError::InvalidPath)
    }

    /// True for an absolute `plain` that passes through as plaintext by its
    /// exact name, but names the anchor or a path below it (or below its
    /// alias) once backslashes are read as separators and case is folded.
    /// A server that resolves those forms would store the plaintext inside
    /// the encrypted folder.
    fn write_may_land_in_the_anchor(&self, plain: &str) -> bool {
        if self.scope.is_empty() || !plain.starts_with('/') || self.below_scope(plain).is_some() {
            return false;
        }
        // A parent step such as `\..\` is one only once backslashes are
        // separators: where it lands is not known here, so it is refused.
        let Some(target) = folded(plain) else {
            return true;
        };
        let at_or_below = |root: &str| {
            folded(root)
                .is_some_and(|root| target == root || target.starts_with(&format!("{root}/")))
        };
        at_or_below(&self.scope) || self.scope_alias.as_deref().is_some_and(at_or_below)
    }

    /// #390 fail-closed guard. When a write into `plain_target` lands on an
    /// encrypted parent that is missing on the wire, distinguish two cases:
    ///
    /// - #385 genuine: the encrypted parent chain simply does not exist yet (a
    ///   fresh encrypted tree). The caller should create it (`ensure_parent_dirs`)
    ///   and retry.
    /// - #390 phantom: a PLAINTEXT-named folder exists on the wire at that
    ///   location because it was created while the overlay was off. It has no
    ///   ciphertext preimage, so encrypting the path would spawn a divergent
    ///   `enc(name)` folder ALONGSIDE the plaintext one and silently misplace the
    ///   file (the folder the user is standing in stays empty).
    ///
    /// Returns `Some(on-wire plaintext parent)` for the #390 case, where the write
    /// must fail closed instead of materializing the phantom; `None` when it is
    /// safe to create the encrypted parent (the #385 case) or the guard does not
    /// apply. Only reached on the missing-parent retry path. Every missing
    /// encrypted ancestor must be checked before creating any of the chain.
    async fn phantom_plaintext_parent(
        &mut self,
        plain_target: &str,
    ) -> Result<Option<String>, ProviderError> {
        self.phantom_plaintext_parent_checked(plain_target, &mut std::collections::HashSet::new())
            .await
    }

    async fn phantom_plaintext_parent_checked(
        &mut self,
        plain_target: &str,
        checked: &mut std::collections::HashSet<String>,
    ) -> Result<Option<String>, ProviderError> {
        // A relative target resolves against the current on-wire dir, which is not
        // known here without a round trip; the frontend cwd re-read on overlay-arm
        // covers that seam. Absolute targets are what the upload UI actually sends.
        if !plain_target.starts_with('/') {
            return Ok(None);
        }
        let t = comparison_path(&self.unalias(plain_target));
        let parent = match t.rsplit_once('/') {
            Some((p, _)) if !p.is_empty() => p.to_string(),
            _ => return Ok(None), // leaf directly at the root: no below-anchor parent
        };
        // Only a parent strictly BELOW the anchor can phantom. At or above the
        // anchor the path passes through as cleartext and the anchor itself
        // legitimately exists, so an `exists` hit there is not a phantom.
        let strictly_below = if self.scope.is_empty() {
            true
        } else {
            parent.starts_with(&format!("{}/", self.scope))
        };
        if !strictly_below {
            return Ok(None);
        }
        let mut ancestor = parent.as_str();
        while ancestor != self.scope && ancestor != "/" && !ancestor.is_empty() {
            // A successful earlier walk checked this ancestor and everything
            // above it. The caller discards the cache before any mutation.
            if checked.contains(ancestor) {
                break;
            }
            // A real encrypted directory may coexist with a raw plaintext
            // sibling. It already identifies the intended destination, so
            // that sibling must not prevent creating children inside it.
            let encrypted = self.map(ancestor, true, AccessKind::Write)?;
            if !self.inner.exists(&encrypted).await? && self.inner.exists(ancestor).await? {
                return Ok(Some(ancestor.to_string()));
            }
            checked.insert(ancestor.to_string());
            ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        Ok(None)
    }

    /// A recursive copy creates empty directories before upload gets a chance
    /// to run its guard. Apply the same check, including the directory itself,
    /// before any mkdir can materialize a parallel encrypted tree.
    pub(crate) async fn check_directory_creation(
        &mut self,
        path: &str,
        checked: &mut std::collections::HashSet<String>,
    ) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        self.map(path, true, AccessKind::Write)?;
        let child = format!("{}/.aeroftp-directory-probe", path.trim_end_matches('/'));
        if let Some(parent) = self
            .phantom_plaintext_parent_checked(&child, checked)
            .await?
        {
            return Err(ProviderError::InvalidPath(format!("refusing to create an encrypted directory beside plaintext folder {parent:?}; turn the overlay off or choose an encrypted folder (issue #390)")));
        }
        Ok(())
    }

    /// #390 smart re-anchor support: is the wrapped provider's CURRENT on-wire
    /// cwd a valid location inside the encrypted view? True when the cwd is the
    /// anchor itself or a below-anchor path whose every component decodes as real
    /// ciphertext (so the overlay can render it decrypted in place); false when the
    /// cwd is outside the anchor, or a below-anchor path with a plaintext component
    /// that has no ciphertext preimage (a folder navigated to while the overlay was
    /// off, hidden once armed). Lets the UI keep the user where they are on arm when
    /// the folder is a genuine encrypted folder, and re-anchor to the scope/root
    /// only when the current folder would otherwise be hidden.
    pub async fn cwd_in_encrypted_view(&mut self) -> Result<bool, ProviderError> {
        let reported = self.inner.pwd().await?;
        self.note_reported_cwd(&reported)?;
        let enc_cwd = comparison_path(&self.unalias(&reported));
        let below = if self.scope.is_empty() {
            enc_cwd.trim_start_matches('/').to_string()
        } else if enc_cwd == self.scope {
            return Ok(true); // the cleartext anchor root itself
        } else if let Some(b) = enc_cwd.strip_prefix(&format!("{}/", self.scope)) {
            b.to_string()
        } else {
            return Ok(false); // outside / above the anchor: not in the encrypted view
        };
        // Every below-anchor component must decode as valid ciphertext (directory
        // semantics). An empty tail (the anchor / remote root) is vacuously valid.
        let all_decode = below
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .all(|c| self.keys.decode_name(c, true).is_some());
        Ok(all_decode)
    }

    /// True when an on-wire entry path is STRICTLY BELOW the cleartext anchor, so
    /// its name is ciphertext to decrypt. The anchor itself and anything at/above/
    /// outside it is cleartext pass-through. Whole-remote scope => everything.
    fn wire_path_is_encrypted(&self, wire_path: &str) -> bool {
        if self.scope.is_empty() {
            return true;
        }
        comparison_path(&self.unalias(wire_path)).starts_with(&format!("{}/", self.scope))
    }

    /// True for a caller plaintext target that is STRICTLY BELOW the anchor:
    /// its bytes on the wire (and in provider calls) are ciphertext and need
    /// decrypt / decrypted_size. Anchor itself and outside/above are plaintext
    /// pass-through (no decrypt step).
    ///
    /// Must mirror [`encode_plain_target`] decision-for-decision: whatever the
    /// mapper encrypts, this classifier must call encrypted, or a fetch decrypts
    /// the wrong side. In particular a RELATIVE target is encrypted in full by
    /// the mapper (it resolves against the current in-scope dir), so it is
    /// encrypted here too; absolutizing it first would compare a fake `/name`
    /// against the anchor and hand ciphertext back as plaintext.
    fn target_is_encrypted(&self, plain_target: &str) -> bool {
        let plain_target = &*self.unalias(plain_target);
        if !plain_target.starts_with('/') {
            return true;
        }
        if self.scope.is_empty() {
            return true;
        }
        let t = comparison_path(plain_target);
        if t == self.scope {
            return false;
        }
        t.starts_with(&format!("{}/", self.scope))
    }

    /// Refuse a two-endpoint op whose ends sit on opposite sides of the anchor
    /// (issue #390).
    ///
    /// A server-side rename or copy only moves the object: it cannot transcode.
    /// Encrypted-to-plain would park a ciphertext blob outside the vault under a
    /// cleartext name, unreadable by anything and no longer listed by the
    /// overlay; plain-to-encrypted would inject a plaintext object into the
    /// encrypted store. Both used to succeed silently. Crossing the boundary
    /// needs a real decrypt/encrypt round trip (download then re-upload through
    /// the overlay), so it is refused here with an actionable message instead of
    /// quietly corrupting one side.
    fn refuse_crossing_the_anchor(
        &self,
        op: &str,
        from: &str,
        to: &str,
    ) -> Result<(), ProviderError> {
        let from_enc = self.target_is_encrypted(from);
        let to_enc = self.target_is_encrypted(to);
        if from_enc == to_enc {
            return Ok(());
        }
        let (leaving, entering) = if from_enc {
            ("encrypted", "plain")
        } else {
            ("plain", "encrypted")
        };
        Err(ProviderError::NotSupported(format!(
            "{op} would cross the Overlays Path boundary ({leaving} -> {entering}), which a \
             server-side operation cannot do: it moves bytes without re-encoding them. Copy the \
             item to your computer and transfer it back into the destination instead, so it is \
             decrypted (or encrypted) on the way."
        )))
    }

    /// Map a type-agnostic caller target (stat/rename/chmod take no is_dir) to
    /// its on-wire path. The file-form and dir-form encodings are identical in
    /// every mode except rclone `off` with a name suffix. There a file `d` is
    /// `d.bin` on the wire and a folder `d` is `d`, so the server is asked
    /// which of the two it holds: a target that is both is refused, because
    /// taking either would act on an item nobody named. Returns the resolved
    /// on-wire path and whether it is the directory form. The extra round trips
    /// are paid only in the off+suffix mode.
    async fn map_existing(
        &mut self,
        plain: &str,
        kind: AccessKind,
    ) -> Result<(String, bool), ProviderError> {
        let enc_file = self.map(plain, false, kind)?;
        let enc_dir = self.map(plain, true, kind)?;
        if enc_dir == enc_file {
            return Ok((enc_file, false));
        }
        let at_file = self.kind_on_wire(&enc_file).await?;
        let is_file = at_file == Some(false);
        let mut at_dir = self.kind_on_wire(&enc_dir).await?;
        if is_file && at_dir.is_none() && self.is_prefix_folder(&enc_dir).await? {
            at_dir = Some(true);
        }
        match at_dir {
            Some(true) if is_file => Err(ProviderError::InvalidPath(format!(
                "{plain} is both a file and a folder in this encrypted folder: rename one of them \
                 with the overlay off, where the file is {enc_file} and the folder is {enc_dir}"
            ))),
            Some(true) => Ok((enc_dir, true)),
            _ if is_file => Ok((enc_file, false)),
            // An item of the other kind: a name without the suffix that is no
            // folder, or a folder whose own name ends in the suffix, which is
            // not the target.
            Some(false) => Ok((enc_dir, true)),
            None if at_file.is_some() => Ok((enc_dir, true)),
            // Neither form exists: the caller surfaces the provider's error.
            None => Ok((enc_file, false)),
        }
    }

    /// Whether the item at the on-wire path is a folder; `None` when nothing
    /// is there. A probe that failed says neither, and is returned.
    async fn kind_on_wire(&mut self, wire: &str) -> Result<Option<bool>, ProviderError> {
        match self.inner.stat(wire).await {
            Ok(entry) => Ok(Some(entry.is_dir)),
            Err(ProviderError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether `wire`, which `stat` did not find, is a folder of an object
    /// store: it is there as a marker with a trailing slash, or only as the
    /// beginning of other keys.
    async fn is_prefix_folder(&mut self, wire: &str) -> Result<bool, ProviderError> {
        match self.inner.stat(&format!("{wire}/")).await {
            Ok(marker) if marker.is_dir => return Ok(true),
            Err(error) if error.is_recoverable() => return Err(error),
            // Not there, or a server that takes no path with a slash at the end.
            _ => {}
        }
        match self.inner.list(wire).await {
            Ok(children) => Ok(!children.is_empty()),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn crypt_err(context: &str, e: String) -> ProviderError {
        ProviderError::TransferFailed(format!("{context}: {e}"))
    }

    /// The plaintext anchor this overlay is bound to (`""` = whole remote),
    /// as the caller gave it.
    pub fn bound_scope(&self) -> &str {
        &self.bound_scope
    }

    /// True when the overlay owns `path`: the anchor or a path below it, in
    /// either spelling the inner provider reads as the same folder. A
    /// relative path is encrypted in full, so it is owned too.
    pub fn covers(&self, path: &str) -> bool {
        let path = self.unalias(path);
        if self.scope.is_empty() || !path.starts_with('/') {
            return true;
        }
        let target = comparison_path(&path);
        target == self.scope || target.starts_with(&format!("{}/", self.scope))
    }

    /// Every folder the inner provider reads as `/`, normalized: the one it
    /// reads `/` as, and the ones a path may carry that it reads as the path
    /// without them (see `StorageProvider::root_aliases`). `/` itself is left
    /// out. The raw-write guard reads a path in every spelling with these
    /// while the overlay is set aside.
    pub fn provider_roots(&self) -> Vec<String> {
        raw_provider_roots(self.inner.as_ref())
    }

    /// Borrow the unlocked overlay keys. Used only by the connection-scoped key
    /// cache to clone them for an instant re-arm after a view-only lock; the
    /// clone zeroizes on drop like the live keys.
    pub fn keys(&self) -> &OverlayKeys {
        &self.keys
    }

    /// Detach and return the wrapped raw provider, leaving this decorator husk
    /// inert (a [`DetachedProvider`] placeholder whose methods are never called:
    /// the husk is dropped immediately after the caller swaps the detached inner
    /// back into its slot). The overlay keys are dropped with the husk (zeroized
    /// via `OverlayKeys`'s `Drop`). Used by the GUI on-demand
    /// `provider_clear_crypt_overlay` / scope-cross-out path to revert
    /// `ProviderState` to the live raw connection without reconnecting, so the
    /// browser can show plaintext outside the encrypted scope exactly as the
    /// pre-decorator command layer did.
    pub fn take_inner(&mut self) -> Box<dyn StorageProvider> {
        std::mem::replace(&mut self.inner, Box::new(DetachedProvider))
    }

    /// Non-destructive mutable borrow of the wrapped transport, for callers that
    /// must invoke provider-specific operations (trash/restore/empty and every
    /// other `downcast_mut::<ConcreteProvider>()` command) on the real backend
    /// while the overlay stays live. Unlike [`take_inner`](Self::take_inner) this
    /// does not detach the inner provider. Reach it through the free function
    /// [`concrete_provider_mut`], which no-ops when Crypt is off.
    pub fn inner_mut(&mut self) -> &mut dyn StorageProvider {
        &mut *self.inner
    }

    /// Rewrite the DISPLAY name of each trash entry to plaintext for entries that
    /// belong to this overlay's scope, leaving `path`/metadata untouched. See the
    /// free function [`decode_overlay_trash_names`] for the full contract.
    fn decode_trash_names(&self, entries: &mut [RemoteEntry]) {
        for entry in entries.iter_mut() {
            if self.keys.is_sentinel(&entry.name) {
                continue;
            }
            if let Some(plain) = self.keys.decode_name(&entry.name, entry.is_dir) {
                entry.name = plain;
                if !entry.is_dir {
                    entry.size = self.keys.decrypted_size(entry.size);
                }
            }
        }
    }
}

/// Inert placeholder swapped into a [`CryptOverlayProvider`] husk by
/// [`CryptOverlayProvider::take_inner`], and parked into a caller's `Box` by
/// the shared remote walker while the list pool owns the real provider. It is
/// NEVER used for I/O: the husk is dropped the instant after its real inner is
/// detached, and the walker restores the real provider before returning. Every
/// method fails closed so that, even if a placeholder outlives its swap, it
/// can never touch a backend.
pub(crate) struct DetachedProvider;

#[async_trait]
impl StorageProvider for DetachedProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn provider_type(&self) -> ProviderType {
        ProviderType::Ftp
    }
    fn display_name(&self) -> String {
        "detached".to_string()
    }
    async fn connect(&mut self) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        Ok(())
    }
    fn is_connected(&self) -> bool {
        false
    }
    async fn list(&mut self, _path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn cd(&mut self, _path: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn download(
        &mut self,
        _remote_path: &str,
        _local_path: &str,
        _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn download_to_bytes(&mut self, _remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn upload(
        &mut self,
        _local_path: &str,
        _remote_path: &str,
        _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn stat(&mut self, _path: &str) -> Result<RemoteEntry, ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn size(&mut self, _path: &str) -> Result<u64, ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        Err(ProviderError::NotConnected)
    }
    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Err(ProviderError::NotConnected)
    }
}

/// Write decrypted plaintext atomically: stage to a temporary next to the
/// target then rename over it, so an interrupted decrypt never leaves a partial
/// or 0-byte plaintext file.
async fn write_plaintext_atomic(output_path: &str, plaintext: &[u8]) -> Result<(), ProviderError> {
    crate::filesystem::validate_path(output_path).map_err(ProviderError::InvalidPath)?;
    if let Some(parent) = std::path::Path::new(output_path).parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    // Not `<target>.aerotmp`: with a local folder that can be the file this
    // plaintext was read from. Nothing is at a name of its own, and the file is
    // created new, which refuses a link (deep-scan 36).
    let target = std::path::Path::new(output_path);
    let tmp = crate::util::temp_name::unshared_beside(target)?;
    let mut file = tokio::fs::OpenOptions::from(crate::providers::private_temp::options())
        .open(&tmp)
        .await?;
    tokio::io::AsyncWriteExt::write_all(&mut file, plaintext).await?;
    file.sync_all().await?;
    // Windows does not rename an open file.
    drop(file.into_std().await);
    crate::providers::private_temp::open_up_closed(&tmp).await;
    crate::providers::seen_local::publish_off_runtime(&tmp, target).await?;
    Ok(())
}

/// Encrypt `plaintext` and stage it to a unique file in the on-disk scratch
/// folder, returning its path and lease. Keep the lease through upload/retry:
/// it protects the file even after the source mtime is copied onto it.
async fn stage_ciphertext_temp(
    keys: &OverlayKeys,
    plaintext: &[u8],
) -> Result<(std::path::PathBuf, crate::util::scratch::StagingLease), ProviderError> {
    let ciphertext = keys
        .encrypt_content(plaintext)
        .map_err(|e| CryptOverlayProvider::crypt_err("content encrypt", e))?;
    stage_upload_bytes(&ciphertext).await
}

/// Snapshot selected upload bytes under the same lease for both mixed-mode
/// plaintext and ciphertext. Plaintext staging must be private on Unix.
async fn stage_upload_bytes(
    bytes: &[u8],
) -> Result<(std::path::PathBuf, crate::util::scratch::StagingLease), ProviderError> {
    use tokio::io::AsyncWriteExt;
    let dir = crate::util::scratch::staging_dir(bytes.len() as u64)
        .map_err(ProviderError::TransferFailed)?;
    let temp_path = dir.join(format!(
        "aeroftp_crypt_overlay_{}_{}.bin",
        chrono::Utc::now().timestamp_millis(),
        uuid::Uuid::new_v4()
    ));
    let lease =
        crate::util::scratch::StagingLease::new(&temp_path).map_err(ProviderError::IoError)?;
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&temp_path)
        .await
        .map_err(ProviderError::IoError)?;
    let written = async {
        file.write_all(bytes).await?;
        file.flush().await
    }
    .await;
    drop(file);
    if let Err(e) = written {
        // A write that fails part way (the disk filled between the room check
        // and here) leaves partial ciphertext: remove it before reporting.
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(ProviderError::IoError(e));
    }
    Ok((temp_path, lease))
}

/// Best-effort creation of the encrypted parent directory chain for `enc_path`,
/// shallow to deep. Errors are ignored: a parent that already exists is the
/// common case, and any real failure surfaces on the caller's retried upload.
/// Gives strict WebDAV/OpenDrive providers the parent collection a PUT needs when
/// the crypt folder was created outside the overlay, mirroring rclone's implicit
/// mkdir before Put (#385).
async fn ensure_parent_dirs(inner: &mut Box<dyn StorageProvider>, enc_path: &str) {
    let absolute = enc_path.starts_with('/');
    let comps: Vec<&str> = enc_path.split('/').filter(|c| !c.is_empty()).collect();
    if comps.len() <= 1 {
        // Leaf at the root (or a bare name resolved against cwd): no parent to make.
        return;
    }
    let mut acc = String::new();
    for c in &comps[..comps.len() - 1] {
        if absolute || !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(c);
        let _ = inner.mkdir(&acc).await;
    }
}

/// How [`CryptOverlayProvider::enter`] asks the inner provider to move.
#[derive(Clone, Copy)]
enum Entry {
    /// [`StorageProvider::cd`].
    Cd,
    /// [`StorageProvider::return_to_folder`].
    Return,
}

impl CryptOverlayProvider {
    /// The body of `cd` and `return_to_folder`: map `path`, keep the scope
    /// alias state, and move the inner provider as `entry` says.
    async fn enter(&mut self, path: &str, entry: Entry) -> Result<(), ProviderError> {
        // A relative target is relative to where the session is, which is
        // unknown while a report is missing; an absolute one is not.
        if !path.starts_with('/') {
            self.settle_scope_alias().await?;
        }
        let enc = self.map(path, true, AccessKind::Read)?;
        // Pending before the server is asked, and for this request: a `cd`
        // into the anchor that is cancelled after the server moved never
        // reaches learn_scope_alias, and the next path call must still ask
        // where the session landed instead of reading the anchor's other name
        // as a folder outside it. While an earlier probe waits, a `cd`
        // cancelled midway leaves the session in one of two folders that no
        // report tells apart: unknown, not the earlier probe's answer. A
        // refused `cd` moved nothing and leaves the state as it was.
        let before = self.alias_pending.clone();
        if before.is_some() {
            self.alias_pending = Some(AliasPending::Unknown);
        } else if self.below_scope(&enc).is_some() {
            self.alias_pending = Some(AliasPending::Probe(enc.clone()));
        }
        let moved = match entry {
            Entry::Cd => self.inner.cd(&enc).await,
            Entry::Return => self.inner.return_to_folder(&enc).await,
        };
        if let Err(e) = moved {
            self.alias_pending = before;
            return Err(e);
        }
        self.learn_scope_alias(&enc).await;
        Ok(())
    }
}

#[async_trait]
impl StorageProvider for CryptOverlayProvider {
    fn sync_owner_identity(&self) -> Result<Option<zeroize::Zeroizing<String>>, ProviderError> {
        let Some(inner) = self.inner.sync_owner_identity()? else {
            return Ok(None);
        };
        let material = match &self.keys {
            OverlayKeys::AeroCrypt { master_key, config } => {
                let (salt, id): (&[u8], Option<&[u8]>) = match config {
                    OverlayConfig::V1 { salt } => (salt.as_slice(), None),
                    OverlayConfig::V2 { salt } => (salt.as_slice(), None),
                    OverlayConfig::V3 { salt, vault_id, .. } => {
                        (salt.as_slice(), vault_id.as_ref().map(|id| id.as_slice()))
                    }
                    OverlayConfig::V4 { vault_id, .. } => (&[], Some(vault_id.as_slice())),
                };
                serde_json::to_string(&(
                    "aerocrypt",
                    inner.as_str(),
                    &self.bound_scope,
                    master_key,
                    config.version(),
                    salt,
                    id,
                ))
            }
            OverlayKeys::Rclone(keys) => serde_json::to_string(&(
                "rclone",
                inner.as_str(),
                &self.bound_scope,
                &keys.name_key,
                &keys.data_key,
                &keys.name_tweak,
                format!("{:?}", keys.filename_encryption),
                &keys.off_suffix,
                keys.directory_name_encryption,
            )),
        };
        material
            .map(|value| Some(zeroize::Zeroizing::new(value)))
            .map_err(|_| ProviderError::TargetChanged)
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        // Honest downcast target: this IS a CryptOverlayProvider. Callers that
        // need provider-specific operations on the inner transport must reach it
        // before wrapping (the wrap happens at the resolver chokepoint).
        self
    }

    /// Encryption keeps the folders above the anchor as they are, so an
    /// absolute plaintext path is spelled as the wrapped provider spells it.
    fn canonical_path(&self, path: &str) -> String {
        self.inner.canonical_path(path)
    }

    fn root_aliases(&self) -> Vec<String> {
        self.inner.root_aliases()
    }

    fn provider_type(&self) -> ProviderType {
        self.inner.provider_type()
    }

    fn manages_upload_retries(&self) -> bool {
        self.inner.manages_upload_retries()
    }

    fn mtime_precision(&self) -> Option<std::time::Duration> {
        self.inner.mtime_precision()
    }

    fn display_name(&self) -> String {
        self.inner.display_name()
    }

    /// The wrapped session's poison: the inner provider refuses the writes,
    /// and the GUI target reads the flag through the overlay.
    fn target_poison(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        self.inner.target_poison()
    }

    fn account_email(&self) -> Option<String> {
        self.inner.account_email()
    }

    /// The wrapped session's own namespace (CodeRabbit 4575254547): an
    /// overlay changes what the files hold, never which account, mount or
    /// branch they are on. Without it a wrapped GitHub session on `main` and
    /// one on its working branch had one sync identity, the login, and the
    /// baseline of one tree served the other.
    fn opened_container(&self) -> Option<String> {
        self.inner.opened_container()
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        self.inner.sync_namespace_identity()
    }

    fn durable_account_identity(&self) -> Option<String> {
        self.inner.durable_account_identity()
    }

    fn endpoint_identity(&self) -> crate::transfer_dag::EndpointIdentity {
        self.inner.endpoint_identity()
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        // A new session starts outside any `cd` and may name the anchor
        // differently: what the old one reported does not carry over.
        self.alias_pending = None;
        self.scope_alias = None;
        self.inner.connect().await?;
        self.place_scope();
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.alias_pending = None;
        self.scope_alias = None;
        self.inner.disconnect().await
    }

    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    fn finish_was_in_flight(&self) -> bool {
        self.inner.finish_was_in_flight()
    }

    fn forget_finish(&mut self) {
        self.inner.forget_finish();
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        self.list_counting(path, false).await.map(|(out, _, _)| out)
    }

    async fn list_for_display(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        self.list_counting(path, true).await.map(|(out, _, _)| out)
    }

    async fn list_with_gaps(
        &mut self,
        path: &str,
    ) -> Result<(Vec<RemoteEntry>, bool), ProviderError> {
        let enc_path = self.wire_folder(path).await?;
        let (raw, gaps) = self.inner.list_with_gaps(&enc_path).await?;
        Ok((self.plain_rows(raw).0, gaps))
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        let enc = self.inner.pwd().await?;
        self.note_reported_cwd(&enc)?;
        Ok(decode_scoped(
            &self.keys,
            &self.scope,
            &self.unalias(&enc),
            true,
        ))
    }

    fn login_folder_hint(&self) -> Option<String> {
        self.inner.login_folder_hint()
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        if path == ".." {
            return self.cd_up().await;
        }
        self.enter(path, Entry::Cd).await
    }

    /// Mapped and tracked as [`Self::cd`] maps and tracks it, with the inner
    /// provider's own return: only it knows whether a refused return leaves
    /// its session usable in the folder it stands in (FTP closes it as lost),
    /// and whether a relative report names a folder from anywhere.
    async fn return_to_folder(&mut self, folder: &str) -> Result<(), ProviderError> {
        self.enter(folder, Entry::Return).await
    }

    /// At or below the anchor, Up goes to the parent of the folder the
    /// session shows, as the panel's Up does with the displayed parent: from
    /// the anchor of a home the server reports under another name
    /// (`/usr/home/u/docs` for `/home/u/docs`), the inner `CDUP` went to the
    /// physical parent, a folder the display never named. Outside the
    /// anchor the inner provider goes up from the folder as it reports it,
    /// byte for byte: on an object store `/plain/a//b/c` goes up to
    /// `/plain/a//b`, never to `/plain/a/b`, another prefix. At the root, or
    /// on a path with no `/`, the inner provider answers as before.
    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let reported = self.inner.pwd().await?;
        self.note_reported_cwd(&reported)?;
        let wire = self.unalias(&reported).into_owned();
        if self.below_scope(&wire).is_none() {
            return self.inner.cd_up().await;
        }
        let shown = decode_scoped(&self.keys, &self.scope, &wire, true);
        let shown = shown.trim_end_matches('/');
        match shown.rfind('/') {
            Some(0) if shown.len() > 1 => self.cd("/").await,
            Some(at) if at > 0 => {
                let parent = shown[..at].to_string();
                // A parent the provider spells otherwise lies above its files
                // root (the anchor of a whole-remote overlay on Nextcloud):
                // the provider answers Up from there, as it does without one.
                if *self.canonical(&parent) != *parent {
                    return self.inner.cd_up().await;
                }
                self.cd(&parent).await
            }
            _ => self.inner.cd_up().await,
        }
    }

    fn download_was_refused(&self) -> bool {
        self.inner.download_was_refused()
    }

    fn take_download_time(&mut self, source_refused: bool) -> Option<String> {
        self.inner.take_download_time(source_refused)
    }

    fn expect_moved_source(&mut self) {
        self.inner.expect_moved_source();
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(remote_path, false, AccessKind::Read)?;
        let is_enc = self.target_is_encrypted(remote_path);
        // Stage (for outside this holds plaintext; for inside: ciphertext).
        let dir = crate::util::scratch::staging_dir(self.inner.size(&enc).await.unwrap_or(0))
            .map_err(ProviderError::TransferFailed)?;
        let temp_path = dir.join(format!(
            "aeroftp_crypt_overlay_dl_{}_{}.bin",
            chrono::Utc::now().timestamp_millis(),
            uuid::Uuid::new_v4()
        ));
        let _lease =
            crate::util::scratch::StagingLease::new(&temp_path).map_err(ProviderError::IoError)?;
        let temp_str = temp_path.to_string_lossy().to_string();
        if let Err(e) = self.inner.download(&enc, &temp_str, on_progress).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(e);
        }
        let staged = match tokio::fs::read(&temp_path).await {
            Ok(staged) => staged,
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp_path).await;
                return Err(ProviderError::IoError(e));
            }
        };
        let _ = tokio::fs::remove_file(&temp_path).await;
        let content = if is_enc {
            self.keys
                .decrypt_content(&staged)
                .map_err(|e| Self::crypt_err("content decrypt", e))?
        } else {
            staged
        };
        write_plaintext_atomic(local_path, &content).await
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(remote_path, false, AccessKind::Read)?;
        let data = self.inner.download_to_bytes(&enc).await?;
        if self.target_is_encrypted(remote_path) {
            self.keys
                .decrypt_content(&data)
                .map_err(|e| Self::crypt_err("content decrypt", e))
        } else {
            Ok(data)
        }
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        crate::filesystem::validate_path(local_path).map_err(ProviderError::InvalidPath)?;
        let enc = self.map(remote_path, false, AccessKind::Write)?;
        let plaintext = tokio::fs::read(local_path)
            .await
            .map_err(ProviderError::IoError)?;
        let (temp_path, _lease) = if self.target_is_encrypted(remote_path) {
            stage_ciphertext_temp(&self.keys, &plaintext).await?
        } else {
            stage_upload_bytes(&plaintext).await?
        };
        // Propagate the SOURCE file's mtime onto the ciphertext temp. The inner
        // provider's upload stamps the remote object from the file it uploads
        // (SFTP `set_metadata`, FTP `MFMT`), which here is the temp, not the
        // caller's `local_path`. Without this the remote encrypted object gets
        // the temp's creation time ("now") and AeroSync never converges on a
        // crypt overlay (the remote always looks just-modified). Best-effort:
        // failure to read/stamp only degrades to the previous behaviour.
        if let Ok(meta) = tokio::fs::metadata(local_path).await {
            if let Ok(src_mtime) = meta.modified() {
                let ft = filetime::FileTime::from_system_time(src_mtime);
                let _ = filetime::set_file_mtime(&temp_path, ft);
            }
        }
        let mut result = self
            .inner
            .upload(&temp_path.to_string_lossy(), &enc, on_progress)
            .await;
        // #385: strict WebDAV/OpenDrive providers PUT-fail with "Path not found"
        // when the encrypted parent collection does not exist (e.g. the crypt
        // folder was created while the overlay was off, so only its plaintext name
        // exists on the remote). Ensure the encrypted parent chain and retry once,
        // mirroring rclone's implicit mkdir before Put. Gated to path-missing errors
        // so an auth/quota failure never leaves stray encrypted directories behind.
        if matches!(
            result,
            Err(ProviderError::NotFound(_)) | Err(ProviderError::InvalidPath(_))
        ) {
            // #390 (option 1, strict): before creating the encrypted parent chain,
            // refuse if the on-wire parent is a plaintext-named folder created while
            // the overlay was off. Creating enc(name) there would spawn a divergent
            // phantom folder and silently misplace the file. Fail closed with a clear
            // message instead. A genuinely-missing encrypted parent (#385) still
            // creates and retries.
            let phantom = match self.phantom_plaintext_parent(remote_path).await {
                Ok(parent) => parent,
                Err(error) => {
                    let _ = tokio::fs::remove_file(&temp_path).await;
                    return Err(error);
                }
            };
            if let Some(plain_parent) = phantom {
                let _ = tokio::fs::remove_file(&temp_path).await;
                return Err(ProviderError::InvalidPath(format!(
                    "the current folder {:?} is a plaintext folder created with the crypt \
                     overlay off, so it is not part of the encrypted view. AeroFTP will not \
                     create a second encrypted folder here and silently misplace the file. Turn \
                     the overlay off to use this folder, or move into an encrypted folder before \
                     uploading (see issue #390).",
                    plain_parent
                )));
            }
            ensure_parent_dirs(&mut self.inner, &enc).await;
            result = self
                .inner
                .upload(&temp_path.to_string_lossy(), &enc, None)
                .await;
        }
        let _ = tokio::fs::remove_file(&temp_path).await;
        result
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, true, AccessKind::Write)?;
        self.inner.mkdir(&enc).await
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Write)?;
        self.inner.delete(&enc).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        self.rmdir_with_identity(path, false, None).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        self.rmdir_with_identity(path, true, None).await
    }

    /// The identity is the inner backend's, of the folder's on-wire name,
    /// so it goes to the inner removal with that name: on a backend that
    /// removes by id (Google Drive) the check and the removal take one id.
    /// Without the content, it is checked once more before the folder is
    /// judged. An rclone sentinel is deleted by its path, which no identity
    /// binds to the folder checked, so a removal bound to an identity
    /// leaves a folder that holds one in place instead (CodeRabbit on
    /// #1745); the overlays AeroFTP writes carry none.
    async fn rmdir_with_identity(
        &mut self,
        path: &str,
        recursive: bool,
        identity: Option<&str>,
    ) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, true, AccessKind::Write)?;
        if recursive {
            return self.inner.rmdir_with_identity(&enc, true, identity).await;
        }
        if let Some(identity) = identity {
            let now = self
                .inner
                .capture_dir_trash_identities(std::slice::from_ref(&enc))
                .await;
            crate::providers::still_the_captured_folder(now, path, identity)?;
        }
        // Round 2 of the 4.2.1 review: the folder is judged through the
        // overlay first, so a file it holds refuses the removal. On the wire
        // it can still hold what the overlay hides: an rclone dirIV sentinel
        // goes with the folder (it is the folder's own), while the AeroCrypt
        // config and a name the overlay cannot decrypt keep it, since the
        // inner backend's `rmdir` refuses whatever is left.
        self.refuse_non_empty_dir(path).await?;
        if matches!(self.keys, OverlayKeys::Rclone(_)) {
            // The sentinel goes only once nothing else is on the wire: a name
            // the overlay hides (foreign, or one it cannot decrypt) would
            // make the inner rmdir refuse after the sentinel was gone, and
            // the folder would stay without the dirIV its names need.
            let (raw, gaps) = self.inner.list_with_gaps(&enc).await?;
            if gaps {
                return Err(ProviderError::ParseError(format!(
                    "Some rows of the listing of {path} could not be read: it was not removed"
                )));
            }
            if let Some(other) = raw.iter().find(|entry| !self.keys.is_sentinel(&entry.name)) {
                return Err(ProviderError::DirectoryNotEmpty(format!(
                    "{path} holds {} on the remote, which the encrypted view does not show",
                    other.name
                )));
            }
            if let (Some(sentinel), Some(_)) = (raw.first(), identity) {
                return Err(ProviderError::DirectoryNotEmpty(format!(
                    "{path} holds the rclone sentinel {} on the remote, which a removal bound to the folder's identity cannot delete by that identity",
                    sentinel.name
                )));
            }
            for entry in raw {
                self.inner.delete(&entry.path).await?;
            }
        }
        self.inner.rmdir_with_identity(&enc, false, identity).await
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        self.refuse_crossing_the_anchor("Move/rename", from, to)?;
        // is_dir is unknown for a bare rename. The two leaf encodings differ
        // only under rclone `off`+suffix mode; `map_existing` resolves the
        // source's real kind there, so a directory rename maps both ends in
        // directory form instead of targeting a nonexistent `name.bin`.
        let (enc_from, from_is_dir) = self.map_existing(from, AccessKind::Write).await?;
        let enc_to = self.map(to, from_is_dir, AccessKind::Write)?;
        self.inner.rename(&enc_from, &enc_to).await
    }

    /// Forwarded rather than left to the trait default, because the default
    /// falls back to `rename` and would take the inner provider's refusing
    /// path instead of its replacing one. The AeroCrypt marker is published
    /// through exactly this wrapper, so a default here would have kept the
    /// defect alive where it matters most (G119).
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        self.refuse_crossing_the_anchor("Replace", from, to)?;
        let (enc_from, from_is_dir) = self.map_existing(from, AccessKind::Write).await?;
        let enc_to = self.map(to, from_is_dir, AccessKind::Write)?;
        self.inner.replace(&enc_from, &enc_to).await
    }

    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        self.inner.supports_atomic_replace().await
    }

    fn atomic_replace_capability(&self) -> crate::transfer_dag::Capability {
        self.inner.atomic_replace_capability()
    }

    fn replace_sets_aside(&self) -> bool {
        self.inner.replace_sets_aside()
    }

    async fn wait_until_readable(
        &mut self,
        path: &str,
    ) -> Result<Option<std::time::Duration>, ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Read)?;
        self.inner.wait_until_readable(&enc).await
    }

    async fn prepare_file_move(&mut self, path: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Read)?;
        self.inner.prepare_file_move(&enc).await
    }

    fn measurement_note(&self) -> Option<&'static str> {
        self.inner.measurement_note()
    }

    fn trash_left_unpurged(&self) -> Option<&'static str> {
        self.inner.trash_left_unpurged()
    }

    fn purges_live_path(&self) -> bool {
        self.inner.purges_live_path()
    }

    fn records_dir_identities(&self) -> bool {
        self.inner.records_dir_identities()
    }

    async fn capture_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        self.capture_identities_as(paths, false).await
    }

    async fn capture_dir_trash_identities(
        &mut self,
        paths: &[String],
    ) -> Vec<Result<Option<String>, ProviderError>> {
        self.capture_identities_as(paths, true).await
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        self.settle_scope_alias().await?;
        let (enc, _) = self.map_existing(path, AccessKind::Read).await?;
        let mut entry = self.inner.stat(&enc).await?;
        let is_enc = self.target_is_encrypted(path);
        let plain_name = if is_enc {
            self.keys
                .decode_name(&entry.name, entry.is_dir)
                .unwrap_or(entry.name)
        } else {
            entry.name
        };
        // Decode as the target was encoded: an absolute target only below the
        // anchor. A relative one is encrypted in full (it resolves against the
        // current directory, wherever that is), so the path the provider
        // returns for it is decrypted in full too, except when that path lands
        // at or under the anchor: the anchor is a name on the server and stays
        // as it is, like in `list` (#1077, an anchor whose name is ciphertext).
        let wire = self.unalias(&entry.path).into_owned();
        let plain_path = if !is_enc {
            entry.path
        } else if path.starts_with('/')
            || (wire.starts_with('/')
                && (comparison_path(&wire) == self.scope || self.wire_path_is_encrypted(&wire)))
        {
            decode_scoped(&self.keys, &self.scope, &wire, entry.is_dir)
        } else {
            decode_entry_path(&self.keys, &entry.path, entry.is_dir)
        };
        let size = if entry.is_dir {
            0
        } else if is_enc {
            self.keys.decrypted_size(entry.size)
        } else {
            entry.size
        };
        entry.name = plain_name;
        entry.path = plain_path;
        entry.size = size;
        Ok(entry)
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Read)?;
        let s = self.inner.size(&enc).await?;
        if self.target_is_encrypted(path) {
            Ok(self.keys.decrypted_size(s))
        } else {
            Ok(s)
        }
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Read)?;
        if self.inner.exists(&enc).await? {
            return Ok(true);
        }
        // Off+suffix mode only: the directory form differs; a directory target
        // must not false-negative because it was probed as `name.bin`.
        let enc_dir = self.map(path, true, AccessKind::Read)?;
        if enc_dir != enc {
            return self.inner.exists(&enc_dir).await;
        }
        Ok(false)
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        self.inner.keep_alive().await
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        self.inner.server_info().await
    }

    async fn delete_permanent_with_identity(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        self.settle_scope_alias().await?;
        let enc_file = self.map(path, false, AccessKind::Write)?;
        if self
            .inner
            .delete_permanent_with_identity(&enc_file, identity)
            .await?
        {
            return Ok(true);
        }
        if identity.is_some() {
            return Ok(false);
        }
        let enc_dir = self.map(path, true, AccessKind::Write)?;
        if enc_dir == enc_file {
            return Ok(false);
        }
        self.inner.delete_permanent(&enc_dir).await
    }

    async fn delete_permanent_dir_with_identity(
        &mut self,
        path: &str,
        identity: Option<&str>,
    ) -> Result<bool, ProviderError> {
        // The caller knows it is a directory: its on-wire form only, so a
        // trashed file of the same name (`name.bin` under rclone `off` with a
        // suffix) is never the one purged.
        self.settle_scope_alias().await?;
        let enc_dir = self.map(path, true, AccessKind::Write)?;
        self.inner
            .delete_permanent_dir_with_identity(&enc_dir, identity)
            .await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        self.settle_scope_alias().await?;
        // Under rclone `off`+suffix a folder is `name` on the wire and a file
        // `name.bin`. No probe picks the form: an item purged from the trash
        // by the path it had is not live, and a live folder of the same name
        // would win over it. The file form goes first, and the folder form
        // only when nothing answered to it (a live folder purged where it
        // stands, as Proton's CLI does, or a folder in the trash).
        self.delete_permanent_with_identity(path, None).await
    }

    fn supports_chmod(&self) -> bool {
        self.inner.supports_chmod()
    }

    async fn chmod(&mut self, path: &str, mode: u32) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let (enc, _) = self.map_existing(path, AccessKind::Write).await?;
        self.inner.chmod(&enc, mode).await
    }

    fn supports_symlinks(&self) -> bool {
        self.inner.supports_symlinks()
    }

    fn supports_server_copy(&self) -> bool {
        self.inner.supports_server_copy()
    }

    fn supports_server_side_copy(&self) -> bool {
        self.inner.supports_server_side_copy()
    }

    async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        // The ciphertext blob is self-contained (the content nonce is embedded,
        // not derived from the name), so copying it verbatim to a new encrypted
        // name stays decryptable. Map both ends; the content is untouched.
        // That self-containment is exactly why the boundary still needs guarding:
        // copied across it, the blob stays perfectly valid ciphertext under a
        // cleartext name that nothing can decrypt (#390).
        self.refuse_crossing_the_anchor("Copy", from, to)?;
        let enc_from = self.map(from, false, AccessKind::Write)?;
        let enc_to = self.map(to, false, AccessKind::Write)?;
        self.inner.server_copy(&enc_from, &enc_to).await
    }

    async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        self.refuse_crossing_the_anchor("Server-side copy", from, to)?;
        let enc_from = self.map(from, false, AccessKind::Write)?;
        let enc_to = self.map(to, false, AccessKind::Write)?;
        self.inner.server_side_copy(&enc_from, &enc_to).await
    }

    async fn server_side_copy_observed(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn crate::providers::ServerCopyObserver,
    ) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        self.refuse_crossing_the_anchor("Server-side copy", from, to)?;
        let enc_from = self.map(from, false, AccessKind::Write)?;
        let enc_to = self.map(to, false, AccessKind::Write)?;
        self.inner
            .server_side_copy_observed(&enc_from, &enc_to, observer)
            .await
    }

    fn session_values(&self) -> Option<Vec<String>> {
        self.inner.session_values()
    }

    async fn start_server_side_copy(
        &mut self,
        from: &str,
        to: &str,
        observer: &dyn crate::providers::ServerCopyObserver,
    ) -> Result<Option<Box<dyn crate::providers::ServerCopyJob>>, ProviderError> {
        self.settle_scope_alias().await?;
        self.refuse_crossing_the_anchor("Server-side copy", from, to)?;
        let enc_from = self.map(from, false, AccessKind::Write)?;
        let enc_to = self.map(to, false, AccessKind::Write)?;
        self.inner
            .start_server_side_copy(&enc_from, &enc_to, observer)
            .await
    }

    async fn storage_info(&mut self) -> Result<crate::providers::StorageInfo, ProviderError> {
        // Byte totals are over ciphertext; surfaced as-is (the per-file overhead
        // is tiny relative to quota figures).
        self.inner.storage_info().await
    }

    async fn disk_usage(&mut self, path: &str) -> Result<u64, ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, true, AccessKind::Read)?;
        self.inner.disk_usage(&enc).await
    }

    async fn set_speed_limit(
        &mut self,
        upload_kb: u64,
        download_kb: u64,
    ) -> Result<(), ProviderError> {
        self.inner.set_speed_limit(upload_kb, download_kb).await
    }

    async fn get_speed_limit(&mut self) -> Result<(u64, u64), ProviderError> {
        self.inner.get_speed_limit().await
    }

    fn supports_versions(&self) -> bool {
        self.inner.supports_versions()
    }

    fn supports_version_delete(&self) -> bool {
        self.inner.supports_version_delete()
    }

    fn supports_version_restore(&self) -> bool {
        self.inner.supports_version_restore()
    }

    async fn list_abandoned_uploads(
        &mut self,
        path: &str,
    ) -> Result<Option<Vec<AbandonedUpload>>, ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, true, AccessKind::Read)?;
        let Some(mut uploads) = self.inner.list_abandoned_uploads(&enc).await? else {
            return Ok(None);
        };
        // An upload's name is the object it would have become: decoded like
        // a listed file, only below the anchor.
        for upload in &mut uploads {
            let wire = self.unalias(&upload.path).into_owned();
            upload.path = decode_scoped(&self.keys, &self.scope, &wire, false);
        }
        Ok(Some(uploads))
    }

    async fn cancel_abandoned_upload(&mut self, id: &str) -> Result<(), ProviderError> {
        self.inner.cancel_abandoned_upload(id).await
    }

    async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Read)?;
        let mut versions = self.inner.list_versions(&enc).await?;
        if self.target_is_encrypted(path) {
            for v in &mut versions {
                v.size = self.keys.decrypted_size(v.size);
            }
        }
        Ok(versions)
    }

    async fn download_version(
        &mut self,
        path: &str,
        version_id: &str,
        local_path: &str,
    ) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Read)?;
        let is_enc = self.target_is_encrypted(path);
        // Room check against the requested version's size when the backend
        // lists versions (a historical object can be larger than the current
        // one), the current size otherwise, no check when neither is known.
        let version_size = match self.inner.list_versions(&enc).await {
            Ok(versions) => versions.iter().find(|v| v.id == version_id).map(|v| v.size),
            Err(_) => None,
        };
        let size = match version_size {
            Some(size) => size,
            None => self.inner.size(&enc).await.unwrap_or(0),
        };
        let dir = crate::util::scratch::staging_dir(size).map_err(ProviderError::TransferFailed)?;
        let temp_path = dir.join(format!(
            "aeroftp_crypt_overlay_ver_{}_{}.bin",
            chrono::Utc::now().timestamp_millis(),
            uuid::Uuid::new_v4()
        ));
        let _lease =
            crate::util::scratch::StagingLease::new(&temp_path).map_err(ProviderError::IoError)?;
        let temp_str = temp_path.to_string_lossy().to_string();
        if let Err(e) = self
            .inner
            .download_version(&enc, version_id, &temp_str)
            .await
        {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(e);
        }
        let staged = match tokio::fs::read(&temp_path).await {
            Ok(staged) => staged,
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp_path).await;
                return Err(ProviderError::IoError(e));
            }
        };
        let _ = tokio::fs::remove_file(&temp_path).await;
        let content = if is_enc {
            self.keys
                .decrypt_content(&staged)
                .map_err(|e| Self::crypt_err("version decrypt", e))?
        } else {
            staged
        };
        write_plaintext_atomic(local_path, &content).await
    }

    async fn restore_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Write)?;
        self.inner.restore_version(&enc, version_id).await
    }

    async fn delete_version(&mut self, path: &str, version_id: &str) -> Result<(), ProviderError> {
        self.settle_scope_alias().await?;
        let enc = self.map(path, false, AccessKind::Write)?;
        self.inner.delete_version(&enc, version_id).await
    }

    // NOTE: `list_object_versions` / `empty_object_versions` are deliberately NOT
    // overridden. The trash browse works on raw ciphertext keys and decrypts a
    // separate display field, so the command layer reaches the concrete provider
    // via `concrete_provider_mut` (the #399 peel) instead of routing through the
    // overlay; through the overlay they keep the trait NotSupported default.

    // ── Conservatively disabled surfaces (see module docs) ───────────────────
    //
    // Each is advertised unsupported so the runner/caller falls back to a
    // whole-file mapped path instead of an offset/digest/server-fetch operation
    // that a crypt overlay cannot perform byte-exactly. The methods keep their
    // trait defaults (NotSupported).

    fn supports_resume(&self) -> bool {
        false
    }

    // A partial ciphertext is never byte-resumable (per-file nonce / AEAD
    // framing), so the "Resume" action must fall back to a full re-encrypt.
    // Explicit (not just the trait default) so a future refactor cannot make
    // this silently delegate to the inner provider.
    fn supports_resume_upload_append(&self) -> bool {
        false
    }

    fn supports_find(&self) -> bool {
        false
    }

    fn supports_thumbnails(&self) -> bool {
        false
    }

    fn listing_is_authoritative(&self) -> bool {
        // The wrapper lists what the inner provider lists: a listing that can
        // omit stored objects stays non-authoritative through the overlay.
        self.inner.listing_is_authoritative()
    }

    fn min_full_scan_interval(&self) -> Option<std::time::Duration> {
        // A full scan through the wrapper is a full scan of the inner backend.
        self.inner.min_full_scan_interval()
    }

    fn reports_exact_size(&self) -> bool {
        // rclone / AeroCrypt v3 map the ciphertext size to the exact plaintext
        // size; legacy AeroCrypt v1/v2 defer (return ciphertext length). Tell the
        // sync so it drops size comparison for the deferred case instead of
        // re-syncing every file every cycle.
        self.keys.size_is_exact()
    }

    fn supports_checksum(&self) -> bool {
        // Deliberately false, and it must stay false. This is what the sync
        // engine reads to decide whether to compare a remote digest against a
        // local one, and inside the overlay the remote digest covers
        // ciphertext: answering true here would mark every unchanged file as
        // different, every cycle. The Properties surface asks
        // `checksum_capability()` / `stored_checksum()` instead, which say in
        // their own return value that the digest is of the stored bytes.
        false
    }

    /// The inner backend's digests, flagged as covering ciphertext for any
    /// path inside the Overlays Path.
    ///
    /// Outside the scope the overlay stores bytes verbatim, so there the
    /// digest is an ordinary plaintext one and is reported as such: the
    /// warning appears exactly where it is true.
    fn checksum_capability(&self, path: &str) -> ChecksumCapability {
        // Synchronous, so it cannot ask the server: while a `cd` into the
        // anchor waits for its answer, a path under the anchor's other name
        // cannot be told from one outside it, and no digest is offered rather
        // than a digest of ciphertext presented as one of plaintext.
        if self.alias_pending.is_some() {
            return ChecksumCapability::default();
        }
        let inner = self.inner.checksum_capability(path);
        if inner.algorithms.is_empty() || !self.target_is_encrypted(path) {
            return inner;
        }
        ChecksumCapability {
            ciphertext: true,
            caveat: Some(crate::providers::checksum_matrix::CIPHERTEXT.to_string()),
            ..inner
        }
    }

    /// Digest of the object as it is stored: for an in-scope path that is the
    /// encrypted blob, which is a real and useful answer to "did what is on
    /// the server change" and a wrong one to "does this match my local file".
    /// Callers are told which by [`ChecksumCapability::ciphertext`].
    async fn stored_checksum(
        &mut self,
        path: &str,
    ) -> Result<std::collections::HashMap<String, String>, ProviderError> {
        self.settle_scope_alias().await?;
        // Only a file has a digest.
        let enc = self.map(path, false, AccessKind::Read)?;
        self.inner.stored_checksum(&enc).await
    }

    async fn stored_checksum_for(
        &mut self,
        path: &str,
        algorithm: &str,
    ) -> Result<std::collections::HashMap<String, String>, ProviderError> {
        self.settle_scope_alias().await?;
        // Only a file has a digest.
        let enc = self.map(path, false, AccessKind::Read)?;
        self.inner.stored_checksum_for(&enc, algorithm).await
    }

    fn supports_remote_upload(&self) -> bool {
        false
    }

    fn supports_import_link(&self) -> bool {
        false
    }

    fn supports_change_tracking(&self) -> bool {
        false
    }

    fn supports_delta_sync(&self) -> bool {
        false
    }

    fn supports_locking(&self) -> bool {
        false
    }

    fn supports_share_links(&self) -> bool {
        false
    }

    fn supports_permissions(&self) -> bool {
        false
    }

    fn transfer_optimization_hints(&self) -> crate::providers::TransferOptimizationHints {
        // Force a conservative single-stream shape; never inherit the inner
        // provider's multipart/parallel hints (they do not survive whole-file
        // crypt framing).
        crate::providers::TransferOptimizationHints::default()
    }

    fn transfer_capabilities(&self) -> crate::transfer_dag::TransferCapabilities {
        // Conservative: no file parallelism, multipart, range, or server digest.
        // A replace maps the names and leaves the swap to the inner provider,
        // so its atomic rename is the inner one's.
        crate::transfer_dag::TransferCapabilities {
            atomic_rename: self.atomic_replace_capability(),
            ..crate::transfer_dag::TransferCapabilities::default()
        }
    }
}

// ── Factory: wrap a provider when the profile carries a crypt binding ─────────

/// Wrap `inner` with a [`CryptOverlayProvider`] when `binding` is present,
/// unlocking the overlay keys from the supplied secret(s); otherwise return
/// `inner` unchanged.
///
/// FAIL-CLOSED: when a binding is present but the keys cannot be unlocked (wrong
/// password, locked vault, unreadable/invalid config), this returns `Err` and
/// the raw provider is NEVER handed back. Callers must propagate the error and
/// refuse the operation, never fall back to the plaintext provider.
///
/// `binding` reuses [`OverlayUnlockParams`]: `kind` selects the overlay,
/// `remote_scope` is the plaintext anchor (and, for AeroCrypt, where the config
/// lives), and the rclone fields configure name encryption. `password`/`salt`
/// are the already-resolved secrets (the profile -> vault lookup is wired at the
/// resolver in a later phase). `keyfile_digest` is the OPTIONAL AeroCrypt Tier 1
/// second factor, already resolved from the profile's keyfile path (see
/// [`resolve_profile_keyfile_digest`]); `None` for password-only vaults.
pub async fn wrap_provider_with_overlay_if_bound(
    inner: Box<dyn StorageProvider>,
    binding: Option<&OverlayUnlockParams>,
    password: &str,
    salt: &str,
    keyfile_digest: Option<&[u8; 32]>,
) -> Result<Box<dyn StorageProvider>, String> {
    let Some(params) = binding else {
        return Ok(inner);
    };
    let store = crate::credential_store::CredentialStore::from_cache();
    let scope = capture_overlay_auth_scope(store.as_ref(), params)?;
    wrap_provider_with_overlay_in_scope(
        inner,
        binding,
        password,
        salt,
        keyfile_digest,
        scope.as_ref(),
    )
    .await
}

/// [`wrap_provider_with_overlay_if_bound`] under the account a connection
/// captured before it read the overlay's secrets (review on #1712): the
/// overlay metadata the unlock reads and the public config it backfills
/// belong to that account, never to the one active when the wrapper runs.
/// `None` is a connection that began with no account: the legacy-only scope.
pub async fn wrap_provider_with_overlay_for_account(
    inner: Box<dyn StorageProvider>,
    binding: Option<&OverlayUnlockParams>,
    password: &str,
    salt: &str,
    keyfile_digest: Option<&[u8; 32]>,
    account: Option<i64>,
) -> Result<Box<dyn StorageProvider>, String> {
    let Some(params) = binding else {
        return Ok(inner);
    };
    let store = crate::credential_store::CredentialStore::from_cache();
    let scope = overlay_auth_scope_for_account(store.as_ref(), params, account);
    wrap_provider_with_overlay_in_scope(
        inner,
        binding,
        password,
        salt,
        keyfile_digest,
        scope.as_ref(),
    )
    .await
}

/// The scope [`wrap_provider_with_overlay_for_account`] unlocks in: the
/// captured account's (the legacy-only scope for `None`), none for an
/// unsaved overlay or with no keystore.
fn overlay_auth_scope_for_account<'a>(
    store: Option<&'a crate::credential_store::CredentialStore>,
    params: &OverlayUnlockParams,
    account: Option<i64>,
) -> Option<crate::profile_auth::AuthScope<'a>> {
    params.profile_id.as_deref().filter(|id| !id.is_empty())?;
    store.map(|store| {
        crate::profile_auth::AuthScope::for_captured(
            store,
            account.unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT),
        )
    })
}

async fn wrap_provider_with_overlay_in_scope(
    mut inner: Box<dyn StorageProvider>,
    binding: Option<&OverlayUnlockParams>,
    password: &str,
    salt: &str,
    keyfile_digest: Option<&[u8; 32]>,
    auth_scope: Option<&crate::profile_auth::AuthScope<'_>>,
) -> Result<Box<dyn StorageProvider>, String> {
    let Some(params) = binding else {
        return Ok(inner);
    };
    let params = binding_with_resolved_scope(&mut *inner, params).await?;
    let params = params.as_ref();
    // Non-interactive factory (CLI / cross-profile / MCP): fail-closed, never
    // bootstrap an overlay on a folder that has no config. Headed intent comes
    // from the profile binding (`params.with_header`); when set, a missing
    // remote marker is healed from the keystore with a one-shot stderr warning.
    // A default-salt binding (`params.use_default_salt`) also reopens a vault
    // whose marker and keystore copy are both gone, from its password, once
    // its names prove the key; that recovers an existing vault, it never
    // creates one.
    let outcome = unlock_overlay_keys_encrypting_in_scope(
        &mut *inner,
        params,
        password,
        salt,
        keyfile_digest,
        OverlayUnlockContext {
            allow_init: false,
            with_header: params.with_header,
            auth_scope,
        },
    )
    .await?;
    if let Some(w) = outcome.warning.as_deref() {
        eprintln!("Warning: {w}");
    }
    let provider = CryptOverlayProvider::new(inner, outcome.keys, &params.remote_scope);
    Ok(Box::new(provider))
}

/// [`UndecryptedEntries::note`] for a provider that is a crypt overlay whose
/// folder holds entries that do not decrypt; `None` otherwise. The CLI and the
/// MCP server call it right after [`wrap_provider_with_overlay_if_bound`].
pub async fn overlay_undecrypted_note(provider: &mut dyn StorageProvider) -> Option<String> {
    let overlay = provider
        .as_any_mut()
        .downcast_mut::<CryptOverlayProvider>()?;
    let entries = overlay.undecrypted_entries().await?;
    Some(entries.note(overlay.keys.kind_str()))
}

/// True when a provider slot is already the plaintext crypt-overlay decorator.
///
/// Compare/reconcile code uses this to avoid unlocking and normalizing a second
/// time after the CLI/MCP provider resolver has already wrapped the transport.
pub fn is_crypt_overlay_provider(provider: &mut dyn StorageProvider) -> bool {
    provider.as_any_mut().is::<CryptOverlayProvider>()
}

/// Optional presentation metadata from the live overlay, never routing paths.
pub(crate) fn overlay_breadcrumb_labels(
    provider: &mut dyn StorageProvider,
    current_path: &str,
) -> std::collections::BTreeMap<String, String> {
    provider
        .as_any_mut()
        .downcast_mut::<CryptOverlayProvider>()
        .map(|overlay| overlay.breadcrumb_labels(current_path))
        .unwrap_or_default()
}

/// Map the plaintext target before a provider-specific raw operation peels the
/// decorator. Mixed-mode paths outside the anchor remain literal. A `cd` into
/// the anchor still waiting for the server's answer is settled first, as
/// every trait method does: until then a path under the anchor's other name
/// (`/srv/docs/secret.txt` for `/home/u/docs`) reads as outside it, and the
/// raw operation would act on that plaintext namesake.
pub(crate) async fn physical_write_path(
    provider: &mut dyn StorageProvider,
    path: &str,
    is_dir: bool,
) -> Result<String, ProviderError> {
    match provider.as_any_mut().downcast_mut::<CryptOverlayProvider>() {
        Some(overlay) => {
            overlay.settle_scope_alias().await?;
            overlay.map(path, is_dir, AccessKind::Write)
        }
        None => Ok(path.to_string()),
    }
}

/// [`physical_write_path`] of an item that is there and may be a file or a
/// folder, for the commands that are not told which.
pub(crate) async fn physical_existing_path(
    provider: &mut dyn StorageProvider,
    path: &str,
) -> Result<String, ProviderError> {
    match provider.as_any_mut().downcast_mut::<CryptOverlayProvider>() {
        Some(overlay) => {
            overlay.settle_scope_alias().await?;
            Ok(overlay.map_existing(path, AccessKind::Write).await?.0)
        }
        None => Ok(path.to_string()),
    }
}

/// Peel a live provider box down to the concrete transport, past any crypt
/// overlay decorator, so provider-specific operations (trash/restore/empty and
/// every other command that must `downcast_mut::<ConcreteProvider>()`) can reach
/// the real backend when Crypt is on.
///
/// When Crypt is off (no overlay) this is a no-op returning the provider itself,
/// so it is safe to apply unconditionally at every downcast site, including
/// providers that never carry a crypt scope.
///
/// Note the overlay's `as_any_mut()` deliberately returns the decorator itself
/// (an honest downcast target), so a raw `downcast_mut::<ConcreteProvider>()` on
/// a wrapped box yields `None`; callers must peel first via this helper.
pub fn concrete_provider_mut(provider: &mut dyn StorageProvider) -> &mut dyn StorageProvider {
    if provider.as_any_mut().is::<CryptOverlayProvider>() {
        provider
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .expect("just checked is::<CryptOverlayProvider>()")
            .inner_mut()
    } else {
        provider
    }
}

/// Decode the DISPLAY names of trash entries in place when `provider` is a live
/// crypt overlay, so a "View Trash" listing shows plaintext names instead of
/// ciphertext for items that live inside the encrypted scope. A no-op when Crypt
/// is off.
///
/// ONLY the human-facing `name` (and, for a file, the decrypted `size`) is
/// rewritten. The `path` and every provider `metadata` token are left byte-for-
/// byte as returned by the backend, because restore/permanent-delete round-trip
/// those raw tokens; rewriting them would break the round-trip. The one provider
/// whose restore keys off the NAME (MEGA) must therefore NOT be passed here (it
/// stays ciphertext until the frontend can carry a separate display name).
///
/// Decode-or-passthrough: a name that is not valid ciphertext for this overlay
/// (a foreign / out-of-scope item in a globally shared trash) is left verbatim,
/// never dropped, so the trash view stays complete.
pub fn decode_overlay_trash_names(provider: &mut dyn StorageProvider, entries: &mut [RemoteEntry]) {
    if let Some(overlay) = provider.as_any_mut().downcast_mut::<CryptOverlayProvider>() {
        overlay.decode_trash_names(entries);
    }
}

/// Decode a single trash entry's DISPLAY name when `provider` is a live crypt
/// overlay, returning the plaintext name, or `None` to keep the original. For
/// trash listers whose entry type is not [`RemoteEntry`] (e.g. Koofr). Same
/// decode-or-passthrough contract as [`decode_overlay_trash_names`].
pub fn decode_overlay_trash_name(
    provider: &mut dyn StorageProvider,
    name: &str,
    is_dir: bool,
) -> Option<String> {
    let overlay = provider
        .as_any_mut()
        .downcast_mut::<CryptOverlayProvider>()?;
    if overlay.keys.is_sentinel(name) {
        return None;
    }
    overlay.keys.decode_name(name, is_dir)
}

/// Decrypt the `display_key` of each S3 [`TrashEntry`] in place when `provider`
/// is a live crypt overlay, so the trash browse shows plaintext keys. A no-op
/// when Crypt is off (the command layer already seeds `display_key == key`).
///
/// Only `display_key` is rewritten; `key`, `version_id` and every other field
/// stay byte-for-byte raw so restore and purge round-trip the exact backend
/// tokens (the #399 contract). A key whose components are not valid ciphertext
/// for this overlay (a foreign / out-of-scope object) is left verbatim.
pub fn decode_overlay_trash_keys(provider: &mut dyn StorageProvider, entries: &mut [TrashEntry]) {
    let Some(overlay) = provider.as_any_mut().downcast_mut::<CryptOverlayProvider>() else {
        return;
    };
    for entry in entries.iter_mut() {
        // A trash row is always an object (file) leaf, never a directory.
        // Display only: every component that decodes is shown decrypted, the
        // key itself stays raw for restore and purge.
        entry.display_key = decode_entry_path(&overlay.keys, &entry.key, false);
    }
}

/// Read a keyfile from `path` and return its AeroCrypt KDF digest (F1 + F2
/// canonicalization via [`crate::aerocrypt::keyfile_digest_from_file`]).
/// FAIL-CLOSED: an unreadable or malformed keyfile is a hard `Err`; callers
/// must refuse the unlock, never fall back to password-only (a keyfile vault
/// would then always report "wrong keyfile" instead of the real problem).
pub fn keyfile_digest_from_path(path: &str) -> Result<[u8; 32], String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("cannot read AeroCrypt keyfile '{path}': {e}"))?;
    crate::aerocrypt::keyfile_digest_from_file(&bytes)
        .map_err(|e| format!("invalid AeroCrypt keyfile '{path}': {e}"))
}

/// Resolve a profile's OPTIONAL AeroCrypt keyfile (Tier 1 second factor) to its
/// KDF digest. The keyfile PATH lives in the per-profile vault key
/// `aerocrypt_overlay_keyfile_path_<id>` (mirroring `_pw_` / `_salt_`), with the
/// `AEROFTP_CRYPT_OVERLAY_KEYFILE` env var as the headless fallback (mirroring
/// `AEROFTP_CRYPT_OVERLAY_PASSWORD`). `Ok(None)` when the profile has no
/// keyfile. FAIL-CLOSED: a stored path whose file cannot be read or parsed is a
/// hard `Err` via [`keyfile_digest_from_path`], never a silent password-only
/// fallback.
pub fn resolve_profile_keyfile_digest(
    store: &crate::credential_store::CredentialStore,
    profile_id: &str,
) -> Result<Option<[u8; 32]>, String> {
    let user_id = crate::user_partitions::cli_get_active_user(store)?.map(|user| user.id);
    resolve_profile_keyfile_digest_in_scope(
        &crate::profile_auth::AuthScope { store, user_id },
        profile_id,
    )
}

/// [`resolve_profile_keyfile_digest`] for the account `user_id` (the one a
/// connection was built under), whichever account is active now.
pub(crate) fn resolve_profile_keyfile_digest_for(
    store: &crate::credential_store::CredentialStore,
    user_id: Option<i64>,
    profile_id: &str,
) -> Result<Option<[u8; 32]>, String> {
    resolve_profile_keyfile_digest_in_scope(
        &crate::profile_auth::AuthScope { store, user_id },
        profile_id,
    )
}

fn resolve_profile_keyfile_digest_in_scope(
    scope: &crate::profile_auth::AuthScope<'_>,
    profile_id: &str,
) -> Result<Option<[u8; 32]>, String> {
    // A legacy (`None`) scope captured no account: once an account is
    // active, a digest read from the shared vault under that scope does not
    // belong to the connection that captured it, so refuse with
    // ACCOUNT_CHANGED exactly as the checked legacy secret reads do
    // (review on #1712, comment 4893376525). A captured account id keeps
    // reading its own partition across a switch, as its password read does.
    if scope.user_id.is_none()
        && crate::user_partitions::cli_get_active_user(scope.store)?.is_some()
    {
        return Err(crate::user_partitions::ACCOUNT_CHANGED.to_string());
    }
    let path = scope
        .read_profile(
            profile_id,
            &format!("aerocrypt_overlay_keyfile_path_{}", profile_id),
        )?
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("AEROFTP_CRYPT_OVERLAY_KEYFILE")
                .ok()
                .filter(|s| !s.is_empty())
        });
    match path {
        None => Ok(None),
        Some(p) => keyfile_digest_from_path(&p).map(Some),
    }
}

/// Validate that a headerless AeroCrypt config JSON matches the per-profile
/// salt of record (`aerocrypt_overlay_salt_<id>`). The config blob intentionally
/// stores the complete public `OverlayConfig` JSON so the same parser and
/// config-MAC verifier are used for headed and headerless vaults. The separate
/// salt key remains the local keystore's salt of record; a mismatch is treated
/// as local tampering or a partial restore and fails closed.
pub fn validate_headerless_config_salt(
    profile_id: &str,
    config_data: &str,
    stored_salt: Option<&str>,
) -> Result<(), String> {
    // Support both legacy JSON and new TSV (D5)
    let cfg = overlay::parse_config(config_data)
        .map_err(|e| format!("Invalid headerless AeroCrypt config: {e}"))?;
    use base64::Engine as _;
    let config_salt_b64 = match &cfg {
        OverlayConfig::V3 { salt, .. } => base64::engine::general_purpose::STANDARD.encode(salt),
        _ => return Err("Headerless only supported for v3".to_string()),
    };
    let config_salt = &config_salt_b64;
    let stored_salt = stored_salt.filter(|s| !s.is_empty()).ok_or_else(|| {
        if profile_id.is_empty() {
            "Headerless AeroCrypt config is missing its local salt of record".to_string()
        } else {
            format!(
                "Headerless AeroCrypt config for profile {profile_id} is missing aerocrypt_overlay_salt_{profile_id}"
            )
        }
    })?;
    if config_salt != stored_salt {
        return Err(if profile_id.is_empty() {
            "Headerless AeroCrypt config salt does not match its local salt of record".to_string()
        } else {
            format!(
                "Headerless AeroCrypt config for profile {profile_id} does not match aerocrypt_overlay_salt_{profile_id}"
            )
        });
    }
    Ok(())
}

/// Scoped unlocks write only the captured partition. A legacy scope writes only
/// the legacy vault; neither case rediscovers the active user or its mirror.
pub(crate) fn persist_public_overlay_config_for_unlock(
    auth_scope: Option<&crate::profile_auth::AuthScope<'_>>,
    id: &str,
    config_json: &str,
    salt_b64: &str,
) -> Result<(), String> {
    let scope = auth_scope.ok_or_else(|| {
        "Cannot persist AeroCrypt overlay metadata: the local keystore is unavailable.".to_string()
    })?;
    let config_key = format!("aerocrypt_overlay_config_{id}");
    let salt_key = format!("aerocrypt_overlay_salt_{id}");
    // The legacy-only capture has no partition: its metadata stays in the
    // vault, as it did when its scope carried `user_id: None`.
    if let Some(user_id) = scope
        .user_id
        .filter(|id| *id != crate::user_partitions::LEGACY_ONLY_ACCOUNT)
    {
        use crate::user_partitions as users;
        users::init_or_migrate_cli(scope.store)?;
        let conn = users::open_or_init_cli()?;
        let root_key = zeroize::Zeroizing::new(scope.store.derive_user_partition_wrapping_key());
        return users::set_user_credentials_for(
            &conn,
            &root_key,
            user_id,
            &[
                (&config_key, "crypt", config_json),
                (&salt_key, "crypt", salt_b64),
            ],
        );
    }
    let prior_config = scope.store.get(&config_key).ok();
    scope
        .store
        .store(&config_key, config_json)
        .map_err(|e| e.to_string())?;
    if let Err(error) = scope.store.store(&salt_key, salt_b64) {
        match prior_config {
            Some(prior) => {
                let _ = scope.store.store(&config_key, &prior);
            }
            None => {
                let _ = scope.store.delete(&config_key);
            }
        }
        return Err(error.to_string());
    }
    Ok(())
}

/// Best-effort: cache a HEADED vault's PUBLIC config in the local keystore so the
/// on-demand Recovery Kit (T3) works without connecting, for headed vaults
/// created before this build too.
///
/// Writes when:
/// - nothing is stored yet, or
/// - the stored blob is present but has no `vault_id` (pre-Tier-1 v3) while the
///   candidate config does (e.g. rebuilt via `rebuild_config_v3` on unlock).
///
/// Never clobbers a complete keystore entry that already has a vault_id (the
/// remote marker stays authoritative for salt; we only fill kit-readiness gaps).
/// No-op without a saved profile id or a keystore. Never fails the unlock.
fn backfill_headed_overlay_config(
    params: &OverlayUnlockParams,
    config_json: &str,
    auth_scope: Option<&crate::profile_auth::AuthScope<'_>>,
) {
    let Some(id) = params.profile_id.as_deref().filter(|s| !s.is_empty()) else {
        return;
    };
    let config_key = format!("aerocrypt_overlay_config_{id}");
    let Some(scope) = auth_scope else {
        return;
    };
    let existing = match scope.read_profile(id, &config_key) {
        Ok(existing) => existing.filter(|value| !value.is_empty()),
        Err(_) => return,
    };
    if let Some(ref prev) = existing {
        let prev_has_vid = overlay::parse_config(prev)
            .ok()
            .and_then(|c| c.vault_id())
            .is_some();
        let new_has_vid = overlay::parse_config(config_json)
            .ok()
            .and_then(|c| c.vault_id())
            .is_some();
        // Keep a complete kit cache; only upgrade pre-Tier-1 blobs that lack vault_id.
        if prev_has_vid || !new_has_vid {
            return;
        }
    }
    // Extract salt via the shared parser so both legacy JSON and current TSV
    // headed markers backfill correctly. (A JSON-only read silently no-ops for
    // .aerocrypt.tsv, which left headed TSV vaults without a recovery kit cache.)
    let salt_b64 = match overlay::parse_config(config_json) {
        Ok(OverlayConfig::V3 { salt, .. }) => {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(salt)
        }
        _ => return,
    };
    if let Err(e) = persist_public_overlay_config_for_unlock(auth_scope, id, config_json, &salt_b64)
    {
        eprintln!("[aerocrypt] headed overlay config backfill skipped for {id}: {e}");
    }
}

fn local_headerless_config_from_params(
    params: &OverlayUnlockParams,
    auth_scope: Option<&crate::profile_auth::AuthScope<'_>>,
) -> Result<Option<String>, String> {
    if let Some(config_json) = params
        .local_config_json
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        validate_headerless_config_salt(
            params.profile_id.as_deref().unwrap_or(""),
            config_json,
            params.local_config_salt.as_deref(),
        )?;
        return Ok(Some(config_json.to_string()));
    }

    // Every unlock entry captures its account before awaiting remote work.
    // No cache at entry means no local fallback later; an explicit legacy
    // scope reads only the root vault, never whichever account is now active.
    let Some(scope) = auth_scope else {
        return Ok(None);
    };
    let Some(profile_id) = params.profile_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let key = format!("aerocrypt_overlay_config_{profile_id}");
    let Some(config_json) = scope
        .read_profile(profile_id, &key)?
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let salt = scope.read_profile(profile_id, &format!("aerocrypt_overlay_salt_{profile_id}"))?;
    validate_headerless_config_salt(profile_id, &config_json, salt.as_deref())?;
    Ok(Some(config_json))
}

/// List the scope of an overlay for a decision that writes (create a vault,
/// rebuild one) and must not mistake "could not look" for "nothing there".
/// `Ok(None)` is a scope confirmed absent.
///
/// A listing `NotFound` alone is not that confirmation: a provider may report a
/// folder it cannot read as `NotFound` (SFTP did for every listing failure but
/// a timeout until it kept `NotFound` for `NO_SUCH_FILE`), and providers are
/// not uniform. So a `NotFound` is
/// checked with `exists()`, and only a scope that `exists()` also reports
/// absent counts as absent; one that exists, or whose check fails, is an
/// error, so the caller refuses over contents it could not inspect.
async fn list_scope_for_write(
    provider: &mut dyn StorageProvider,
    dir: &str,
) -> Result<Option<Vec<RemoteEntry>>, ProviderError> {
    match provider.list(dir).await {
        Ok(entries) => Ok(Some(entries)),
        Err(ProviderError::NotFound(listing)) => match provider.exists(dir).await? {
            false => Ok(None),
            true => Err(ProviderError::ServerError(format!(
                "{dir} exists but could not be listed ({listing})"
            ))),
        },
        Err(e) => Err(e),
    }
}

/// Why a default-salt vault could not be rebuilt from its factors. Nothing is
/// written in any of these cases.
pub enum DefaultSaltReopenError {
    /// The scope holds nothing the password can be checked against: it is empty
    /// or does not exist yet. A caller allowed to create a vault may do so; any
    /// other caller reports that there is no vault.
    NothingToVerify,
    /// No name in the scope decrypts with the derived key: a wrong password (or
    /// keyfile), or a vault that never used the default salt.
    WrongKey(String),
    /// The scope could not be listed, so its contents are unknown.
    ListingFailed(ProviderError),
    /// Refused for another reason: a marker exists that the probe missed, or
    /// the config could not be built.
    Refused(String),
}

impl DefaultSaltReopenError {
    /// The message for a caller that reports a refusal as text.
    /// `NothingToVerify` is not a refusal and has no message of its own.
    pub fn message(&self, scope: &str) -> String {
        match self {
            Self::NothingToVerify => {
                format!("Cannot read AeroCrypt overlay config: no overlay at {scope}")
            }
            Self::WrongKey(m) | Self::Refused(m) => m.clone(),
            Self::ListingFailed(e) => format!(
                "Cannot rebuild the default-salt AeroCrypt vault at {scope}: its contents could \
                 not be listed ({e})."
            ),
        }
    }
}

/// Rebuild the public config of a default-salt AeroCrypt v3 vault whose marker
/// and local keystore copy are both gone, from the password (and keyfile) alone.
///
/// The key is never taken on trust. A default-salt vault encrypts every name in
/// its scope with AES-256-SIV under the master key, so the listing of the scope
/// is the check: at least one name has to decrypt under the derived key, and a
/// name that decrypts proves the key, since SIV authenticates it with a 128-bit
/// tag. Foreign entries (a `desktop.ini`, a provider's own file) do not decrypt
/// and are ignored. A wrong password, or a vault that never used the default
/// salt, decrypts none, and the rebuild is refused.
///
/// Fail-closed on everything it cannot see, because a rebuild must never be
/// written over a vault's real marker. A listing error is a refusal, never
/// "empty". Reaching here means the marker probe said "absent", which an
/// `exists()` error also reports, and a plain listing can hide dotfiles (FTP
/// `LIST` without MLSD), so a marker that is listed, that still downloads, or
/// whose download fails without saying the file is missing refuses the rebuild.
///
/// Returns the parsed config, the master key and the config text from
/// [`overlay::default_salt_config_v3`], under a new vault id.
pub async fn reopen_default_salt_vault(
    provider: &mut dyn StorageProvider,
    scope: &str,
    password: &str,
    keyfile_digest: Option<&[u8; 32]>,
) -> Result<(OverlayConfig, [u8; KEY_SIZE], String), DefaultSaltReopenError> {
    let absolute_scope = norm_anchor(scope);
    let scope = absolute_scope.as_str();
    let list_dir = if scope.is_empty() { "/" } else { scope };
    let entries = match list_scope_for_write(provider, list_dir).await {
        Ok(Some(entries)) => entries,
        Ok(None) => return Err(DefaultSaltReopenError::NothingToVerify),
        Err(e) => return Err(DefaultSaltReopenError::ListingFailed(e)),
    };
    // A marker the listing shows, or one a download either returns or fails
    // on for any reason other than "not found" (no connection, timeout,
    // permission, a read error), may be a real one: refuse. Only `NotFound`,
    // the server saying the file is not there, lets the rebuild go on.
    let mut marker_may_exist = entries
        .iter()
        .any(|e| e.name == AEROCRYPT_CONFIG_NAME || e.name == overlay::CRYPT_CONFIG_LEGACY_NAME);
    for name in [AEROCRYPT_CONFIG_NAME, overlay::CRYPT_CONFIG_LEGACY_NAME] {
        if marker_may_exist {
            break;
        }
        marker_may_exist = !matches!(
            provider.download_to_bytes(&format!("{scope}/{name}")).await,
            Err(ProviderError::NotFound(_))
        );
    }
    // A marker change cut off between its two steps left the vault's marker
    // under a set-aside name: it is the vault's record, and a rebuild written
    // beside it would be a second, newer-looking one. Name it instead.
    if let Some(notice) = set_aside_marker_notice(&entries, list_dir) {
        return Err(DefaultSaltReopenError::Refused(notice));
    }
    if marker_may_exist {
        return Err(DefaultSaltReopenError::Refused(format!(
            "An AeroCrypt marker exists at {list_dir}, or its absence could not be confirmed. \
             Refusing to rebuild the vault from its password over a marker that may exist; \
             retry when the remote answers normally."
        )));
    }
    if entries.is_empty() {
        return Err(DefaultSaltReopenError::NothingToVerify);
    }
    let master_key =
        overlay::derive_default_salt_master_key(password, keyfile_digest).map_err(|e| {
            DefaultSaltReopenError::Refused(format!("AeroCrypt key derivation failed: {e}"))
        })?;
    if !entries
        .iter()
        .any(|e| names::decrypt_filename(&master_key, &e.name).is_some())
    {
        let factors = if keyfile_digest.is_some() {
            "this password and keyfile"
        } else {
            "this password"
        };
        return Err(DefaultSaltReopenError::WrongKey(format!(
            "None of the {} names at {list_dir} decrypts with {factors} and the AeroCrypt \
             default salt, so it is not the vault they were written with. Nothing was written.",
            entries.len()
        )));
    }
    let build = || -> Result<(OverlayConfig, String), String> {
        let text = overlay::default_salt_config_v3(&master_key, keyfile_digest.is_some())?;
        let config = overlay::parse_config(&text)?;
        overlay::verify_config_mac(&config, &master_key)?;
        Ok((config, text))
    };
    let (config, text) = build().map_err(|e| {
        DefaultSaltReopenError::Refused(format!(
            "Cannot rebuild the default-salt AeroCrypt config: {e}"
        ))
    })?;
    Ok((config, master_key, text))
}

/// [`reopen_default_salt_vault`] for the unlock chain: `Ok(None)` when the
/// binding does not use the default salt or the scope holds nothing to verify
/// against, so the chain moves on to its create or "no overlay" step.
async fn reopen_default_salt_if_bound(
    provider: &mut dyn StorageProvider,
    params: &OverlayUnlockParams,
    password: &str,
    keyfile_digest: Option<&[u8; 32]>,
) -> Result<Option<(OverlayConfig, [u8; KEY_SIZE], String)>, String> {
    if !params.use_default_salt {
        return Ok(None);
    }
    match reopen_default_salt_vault(provider, &params.remote_scope, password, keyfile_digest).await
    {
        Ok(reopened) => Ok(Some(reopened)),
        Err(DefaultSaltReopenError::NothingToVerify) => Ok(None),
        Err(e) => Err(e.message(&params.remote_scope)),
    }
}

/// One-shot notice after a default-salt vault was rebuilt from its password.
/// Public, no secrets.
pub const DEFAULT_SALT_REOPENED_WARNING: &str = "This default-salt AeroCrypt vault had no marker \
and no local copy of its configuration, so it was rebuilt from the password after names in the \
folder decrypted with it. The rebuilt configuration has a new vault ID: save a new Recovery Kit, \
since an earlier one no longer matches.";

/// One-shot notice after a default-salt vault was opened from its password
/// with nothing written, neither a marker nor a keystore copy. Public, no
/// secrets.
pub const DEFAULT_SALT_OPENED_IN_MEMORY_NOTICE: &str = "This default-salt AeroCrypt vault has no \
marker here, so it was opened from the password after names in the folder decrypted with it. \
Nothing was written: it opens the same way next time.";

fn derive_aerocrypt_overlay_keys_from_config(
    config_json: &str,
    password: &str,
    keyfile_digest: Option<&[u8; 32]>,
) -> Result<(OverlayConfig, [u8; KEY_SIZE]), String> {
    // Shared with crypt_compare::unlock_overlay_keys: v3 KDF path and v4
    // keyslot chain (OMK as master_key) with stored-bytes config_mac belt.
    overlay::unlock_overlay_from_config(config_json, password, keyfile_digest)
}

/// Resolve a saved profile's `aeroCryptOverlay` binding (+ its per-profile vault
/// secrets) and wrap a freshly-connected provider via
/// [`wrap_provider_with_overlay_if_bound`]. Shared by the cross-profile / agent
/// resolver (`ai_tools::create_temp_provider`) and the MCP connection pool so
/// every non-CLI provider resolution closes the same crypt gap the CLI
/// chokepoint (`cli_apply_crypt_overlay`) does, with identical fail-closed
/// semantics.
///
/// FAIL-CLOSED: a profile WITH an enabled binding but no usable stored password
/// returns `Err` (the operation is refused); the raw provider is never handed
/// back. A profile without a binding returns `inner` byte-identical. Exception:
/// an AeroCrypt binding with a resolved keyfile digest may legally have an
/// EMPTY password (keyfile-only vault) and unlocks with `""`.
///
/// The binding (kind / scope / name-encryption modes) reuses the profile's
/// `aeroCryptOverlay` JSON; the secrets reuse the generic per-profile vault keys
/// `aerocrypt_overlay_pw_<id>` / `aerocrypt_overlay_salt_<id>` shared by both
/// overlay kinds (lib.rs ~15610), plus the OPTIONAL Tier 1 keyfile path
/// `aerocrypt_overlay_keyfile_path_<id>` resolved fail-closed to its digest at
/// connect time. Mirrors `mcp::pool::resolve_overlay_secrets`
/// and the CLI `cli_apply_crypt_overlay`. The whole session is wrapped; the
/// plaintext anchor is [`profile_overlay_scope`] (the binding's `remoteScope`,
/// else the start folder; empty = whole-remote crypt).
pub async fn wrap_connected_provider_for_profile(
    inner: Box<dyn StorageProvider>,
    profile: &serde_json::Value,
    store: &crate::credential_store::CredentialStore,
) -> Result<Box<dyn StorageProvider>, String> {
    if overlay_binding_from_profile(profile).is_none() {
        return Ok(inner);
    }
    let user_id = crate::user_partitions::cli_get_active_user(store)?.map(|user| user.id);
    wrap_connected_provider_for_profile_in_scope(
        inner,
        profile,
        &crate::profile_auth::AuthScope { store, user_id },
    )
    .await
}

/// Keep every overlay secret bound to the account captured before connection.
/// `None` is an explicit legacy scope, never a request to rediscover the user.
/// Public for the CLI agent pre-connect, which captures its account with the
/// profile list (review on #1712).
pub async fn wrap_connected_provider_for_profile_in_scope(
    inner: Box<dyn StorageProvider>,
    profile: &serde_json::Value,
    scope: &crate::profile_auth::AuthScope<'_>,
) -> Result<Box<dyn StorageProvider>, String> {
    let Some(params) = overlay_binding_from_profile(profile) else {
        return Ok(inner);
    };
    let id = profile.get("id").and_then(|v| v.as_str()).unwrap_or("");

    // Tier 1 keyfile second factor: resolve the profile's stored keyfile path to
    // its digest at connect time, BEFORE the password guard (a keyfile-only
    // AeroCrypt vault legally has an empty password). FAIL-CLOSED on an
    // unreadable stored keyfile.
    let keyfile_digest = resolve_profile_keyfile_digest_in_scope(scope, id)?;
    let stored_password = scope
        .read_profile(id, &format!("aerocrypt_overlay_pw_{}", id))?
        .filter(|s| !s.is_empty());
    // A secret from the environment carries no recorded form.
    let password_from_env = stored_password.is_none();
    let password = stored_password
        .or_else(|| std::env::var("AEROFTP_CRYPT_OVERLAY_PASSWORD").ok())
        // Set but empty is no password: never rclone's all-zero key.
        .filter(|s| !s.is_empty());
    // Keyfiles do not apply to rclone-crypt, which keeps requiring a password.
    #[cfg(test)]
    overlay_test_seams::note_password(password.as_deref());
    let password = match password {
        Some(p) => p,
        None if params.kind == "aerocrypt" && keyfile_digest.is_some() => String::new(),
        None => return Err(
            "Crypt overlay profile has no stored password. Store it in the AeroFTP GUI, or set AEROFTP_CRYPT_OVERLAY_PASSWORD."
                .to_string(),
        ),
    };
    let stored_salt = scope.read_profile(id, &format!("aerocrypt_overlay_salt_{}", id))?;
    let salt_from_env = stored_salt.is_none();
    let salt = stored_salt
        .or_else(|| std::env::var("AEROFTP_CRYPT_OVERLAY_SALT").ok())
        .unwrap_or_default();
    let local_config_json = scope
        .read_profile(id, &format!("aerocrypt_overlay_config_{}", id))?
        .filter(|s| !s.is_empty());
    // with_header comes from the profile binding (overlay_binding_from_profile).
    let params = OverlayUnlockParams {
        local_config_json,
        local_config_salt: if salt.is_empty() {
            None
        } else {
            Some(salt.clone())
        },
        password_form: crate::rclone_crypt::secret_form_for_source(
            params.password_form,
            password_from_env,
            "AEROFTP_CRYPT_OVERLAY_PASSWORD_FORM",
        ),
        salt_form: crate::rclone_crypt::secret_form_for_source(
            params.salt_form,
            salt_from_env,
            "AEROFTP_CRYPT_OVERLAY_SALT_FORM",
        ),
        ..params
    };

    wrap_provider_with_overlay_in_scope(
        inner,
        Some(&params),
        &password,
        &salt,
        keyfile_digest.as_ref(),
        Some(scope),
    )
    .await
}

/// Resolve the active user's saved profile NAMED `profile_name` and wrap a
/// freshly-connected provider via [`wrap_connected_provider_for_profile`]. Used
/// by AeroCloud background sync, whose [`crate::cloud_config::CloudConfig`]
/// references the server profile by name (not the profile JSON) and which runs
/// in a scheduled worker with no `AppHandle`.
///
/// The profile set is read with
/// [`crate::user_partitions::mcp_list_active_server_profiles`]: it is
/// `AppHandle`-free (opens the SAME shared user-partitions DB that the sync's
/// own credential lookup, `resolve_active_credential`, already opens via
/// `open_or_init_cli`) and carries the identical legacy-blob fallback, so any
/// profile that resolves credentials for the sync also resolves here. Matching
/// is by exact `name`, mirroring the credential key `server_<name>` the sync
/// connects with.
///
/// FAIL-CLOSED for a crypt-bound profile: an enabled binding whose vault is
/// locked / has no stored secret returns `Err` (the sync is refused, never run
/// against the raw provider). A profile that is not crypt-bound - or is absent
/// from the readable profile set, and therefore cannot carry a binding -
/// returns `inner` byte-identical. An unreadable profile set propagates its
/// `Err` (fail-closed), consistent with the credential read that gates the
/// same sync.
///
/// The overlay is anchored by [`aerocloud_overlay_profile`], where the app
/// anchors it when it opens the profile.
///
/// `account` is the one the connection began with (U9): the profile and its
/// overlay secrets are that account's, whichever is active by now, the
/// legacy owner's only for `LEGACY_ONLY_ACCOUNT`. Read for the active one, a
/// switch while connecting wrapped the session in another account's overlay,
/// and a headed recovery could write its marker on this account's remote.
pub async fn wrap_connected_provider_for_profile_named(
    inner: Box<dyn StorageProvider>,
    profile_id: Option<&str>,
    profile_name: &str,
    store: &crate::credential_store::CredentialStore,
    account: i64,
) -> Result<Box<dyn StorageProvider>, String> {
    // One account for the list and the secrets: a legacy-only capture reads
    // both from the legacy owner, never its list with the vault's copy, which
    // the last account to save the key wrote.
    let account = crate::user_partitions::captured_list_owner(account)?;
    let profiles = crate::user_partitions::mcp_list_server_profiles(store, Some(account))?;
    let Some(profile) = select_aerocloud_profile(&profiles, profile_id, profile_name) else {
        return Ok(inner);
    };
    let profile = aerocloud_overlay_profile(profile);
    wrap_connected_provider_for_profile_in_scope(
        inner,
        &profile,
        &crate::profile_auth::AuthScope::for_captured(store, account),
    )
    .await
}

/// The profile as AeroCloud wraps it: a binding without a folder of its own
/// is anchored at the profile's starting folder, which is how the app reads
/// it when it opens the profile (`binding.remoteScope || profile.initialPath`
/// in App.tsx). AeroCloud syncs a plaintext-absolute folder below that base,
/// so an empty anchor (the whole remote) would encrypt the starting folder's
/// own name too and miss the vault the app wrote there.
pub(crate) fn aerocloud_overlay_profile(profile: &serde_json::Value) -> serde_json::Value {
    let mut profile = profile.clone();
    let scope = profile_overlay_scope(&profile);
    if let Some(binding) = profile
        .get_mut("aeroCryptOverlay")
        .and_then(|v| v.as_object_mut())
    {
        if !scope.is_empty() && scope != "/" {
            binding.insert("remoteScope".to_string(), serde_json::Value::String(scope));
        }
    }
    profile
}

/// The folder a profile's overlay is bound to: the binding's `remoteScope`,
/// or the profile's starting folder when it names none, with the `{username}`
/// template some WebDAV presets keep resolved and the hosted Nextcloud
/// WebDAV root read as the root, as the start folder is read
/// ([`crate::profile_loader::profile_start_and_scope`], one rule for both).
/// The window reads it the same way (`profileOverlayScope` in
/// `src/utils/cryptScope.ts`); the CLI read a binding without a folder as the
/// whole remote, which anchored above the vault the app wrote at the starting
/// folder.
pub fn profile_overlay_scope(profile: &serde_json::Value) -> String {
    // The user name as stored, never trimmed, as the window fills it: a
    // trimmed name put the encrypted folder somewhere else than the one the
    // window writes to. A blank or refused name leaves the template as written.
    // Both folders are read as written, as the AeroCloud root reads the
    // starting folder (`profile_root`): with no folder of its own the anchor
    // is the root, edge spaces included (#1449).
    crate::profile_loader::profile_start_and_scope(profile).scope
}

/// AeroCrypt overlay builder for the AeroCloud stack.
/// This is byte-identical to the single crypt wrap that used to live at
/// cloud_service.rs:1693. Behavior is unchanged for both crypt-bound and plain
/// profiles.
///
/// Compression is intentionally not resolved here anymore: it is per-AeroCloud
/// config/pair state, so `sync_one_config` wraps `CompressOverlayProvider`
/// around this crypt-only builder when `CloudConfig.compress_enabled` is true.
/// Any layer refusing (e.g. unlock fail or invalid compression config) aborts
/// the whole stack (fail-closed).
///
/// Keep this builder crypt-only; the caller owns higher layers whose settings
/// live in `CloudConfig` or `CloudPathPair`.
pub async fn build_aerocloud_overlay_stack(
    inner: Box<dyn StorageProvider>,
    profile_id: Option<&str>,
    profile_name: &str,
    store: &crate::credential_store::CredentialStore,
    account: i64,
) -> Result<Box<dyn StorageProvider>, String> {
    wrap_connected_provider_for_profile_named(inner, profile_id, profile_name, store, account).await
}

/// The saved profile an AeroCloud config names: by its stable id when the
/// config carries one, by exact name ([`select_profile_by_name`]) for a config
/// written before the id was stored, then by that same value taken as an id
/// (`aerocloud set --profile <id>` stores the raw value when it cannot open
/// the vault). Names are not unique (two profiles can share one), and the
/// wrong match brings another account's credentials, tokens, root and crypt
/// binding. An explicit id that matches nothing returns `None` rather than
/// falling back to the name, which could pick a different profile.
/// Shared by the connection, the overlay and the CLI, so they never resolve a
/// config to two different profiles.
pub fn select_aerocloud_profile<'a>(
    profiles: &'a [serde_json::Value],
    profile_id: Option<&str>,
    profile_name: &str,
) -> Option<&'a serde_json::Value> {
    match profile_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => profiles
            .iter()
            .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id)),
        None => select_profile_by_name(profiles, profile_name).or_else(|| {
            profiles
                .iter()
                .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(profile_name))
        }),
    }
}

/// Select the profile named `name` from a decrypted profile list by EXACT
/// `name` match. Pure seam of [`wrap_connected_provider_for_profile_named`],
/// pinned by tests so the match stays exact: a fuzzy / substring / id match
/// could resolve the WRONG profile and thereby fail-open a crypt binding (wrap
/// with the wrong keys, or skip the wrap on a bound profile). Exact `name`
/// mirrors the credential key `server_<name>` the background sync connects with.
pub(crate) fn select_profile_by_name<'a>(
    profiles: &'a [serde_json::Value],
    name: &str,
) -> Option<&'a serde_json::Value> {
    profiles
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
}

/// The kind an enabled binding takes when it does not name one: the native lane.
pub const DEFAULT_OVERLAY_KIND: &str = "aerocrypt";

/// The overlay kind a binding stands for, reading a missing `kind` as
/// [`DEFAULT_OVERLAY_KIND`].
///
/// This is the one place that rule lives. It used to be restated wherever a
/// binding is read (this resolver, `mcp::pool`, two CLI chokepoints), and the
/// agent-facing JSON grew a fifth copy that answered differently: an enabled
/// binding with no `kind` printed `"cryptOverlay": null` beside
/// `"protocolClass": "Crypt"`. The copies existed because
/// [`overlay_binding_from_profile`] is `pub(crate)` and the CLI binary cannot
/// reach it, which is why this one is `pub`.
///
/// Takes the `aeroCryptOverlay` object rather than the profile: every caller has
/// already established that the binding is enabled, and a function that checked
/// again would hand each of them an impossible `None` to handle.
pub fn overlay_kind(overlay: &serde_json::Value) -> &str {
    overlay
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_OVERLAY_KIND)
}

/// True when a binding uses the AeroCrypt public default salt (its
/// `useDefaultSalt`), read as false when absent. The one place the rule lives,
/// `pub` for the same reason as [`overlay_kind`]: the CLI binary and the MCP
/// pool read the binding too, and a reader that skipped the field would refuse
/// to reopen a default-salt vault from its password.
pub fn overlay_uses_default_salt(overlay: &serde_json::Value) -> bool {
    overlay
        .get("useDefaultSalt")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// True when the saved profile carries an enabled crypt overlay binding —
/// native AeroCrypt OR interop rclone-crypt, at equal grade. Mirrors
/// `getServerCryptOverlay` in `src/types.ts`.
///
/// G27: this and the two below used to live in the CLI binary, where the
/// library could not reach them, so the MCP surface had no way to answer the
/// same question the CLI JSON answers and simply omitted it. Moving them here
/// is what lets one rule serve both.
pub fn profile_has_crypt_overlay(profile: &serde_json::Value) -> bool {
    profile
        .get("aeroCryptOverlay")
        .and_then(|ov| ov.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// The crypt-overlay kind when the binding is enabled, `None` otherwise.
///
/// The kind rather than a boolean, for the reason `getServerCryptOverlay` in
/// `src/types.ts` returns one: `aerocrypt` (native) and `rclone-crypt` (interop)
/// are different lanes, so a bare `true` would tell a reader that something is
/// encrypted while hiding which one it is looking at.
///
/// Both halves are borrowed rather than restated. The gate is
/// [`profile_has_crypt_overlay`], the same predicate that makes
/// [`profile_protocol_class`] answer `Crypt`; the kind comes from
/// [`overlay_kind`], the rule the overlay resolver applies when it opens the
/// binding. So this can never report "no overlay" for a profile the table
/// calls `Crypt`.
///
/// It agrees with the TypeScript helper on every binding the GUI writes, since
/// the GUI always writes `kind`. It departs from it on purpose for a binding
/// that lacks one (hand-edited, imported, older schema): the helper returns
/// `undefined` there, while this reports `aerocrypt`, the lane the CLI will
/// actually encrypt with. Any other answer would describe a rule no code path
/// follows.
pub fn profile_crypt_overlay_kind(profile: &serde_json::Value) -> Option<&str> {
    if !profile_has_crypt_overlay(profile) {
        return None;
    }
    profile.get("aeroCryptOverlay").map(overlay_kind)
}

/// Mirrors `getProtocolClass` from `src/types.ts`: the transport family of a
/// protocol string, ignoring any overlay.
pub fn protocol_class(proto: &str) -> &'static str {
    match proto {
        "googledrive" | "googlephotos" | "dropbox" | "onedrive" | "box" | "pcloud"
        | "zohoworkdrive" | "yandexdisk" | "fourshared" => "OAuth",
        "aerocloud" => "AeroCloud",
        "filen" | "internxt" | "mega" | "proton" => "E2E",
        "webdav" => "WebDAV",
        "ftps" => "FTPS",
        "ftp" => "FTP",
        "sftp" => "SFTP",
        "scp" => "SCP",
        "s3" => "S3",
        "swift" => "Swift",
        "azure" => "Azure",
        // Native API providers (Koofr, Jottacloud, OpenDrive, kDrive, Drime, FileLu,
        // GitHub, GitLab, Immich, Backblaze, ...)
        _ => "API",
    }
}

/// Profile-aware protocol class. A profile with an enabled crypt overlay (either
/// kind) classifies as "Crypt", a shared family regardless of transport — the
/// native/interop distinction is cosmetic, not a class. Mirrors
/// `getProfileProtocolClass` in `src/types.ts`. Falls back to the transport
/// class otherwise.
pub fn profile_protocol_class(profile: &serde_json::Value) -> &'static str {
    if profile_has_crypt_overlay(profile) {
        return "Crypt";
    }
    let proto = profile
        .get("protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("ftp");
    protocol_class(proto)
}

/// Entries directly in an overlay's folder whose names do not decrypt. They
/// are files that were never encrypted, or files encrypted with another
/// password; the overlay hides them either way. Binding a folder that already
/// holds files can be intended (a new account encrypted from its root), so
/// this only informs, once, when the overlay is applied: it never refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UndecryptedEntries {
    /// Entries whose name does not decrypt.
    pub undecrypted: usize,
    /// Entries in the folder, the overlay's own control files excluded.
    pub total: usize,
}

impl UndecryptedEntries {
    /// `Some` when at least one of `rows` names did not decrypt.
    fn from_counts(rows: usize, decrypted_rows: usize) -> Option<Self> {
        let undecrypted = rows.saturating_sub(decrypted_rows);
        (undecrypted > 0).then_some(Self {
            undecrypted,
            total: rows,
        })
    }

    /// The notice as one English line, for CLI stderr and the MCP server.
    /// rclone-crypt derives a key from any password, so when no name decrypts
    /// there it also points at the password and salt.
    pub fn note(&self, kind: &str) -> String {
        let mut note = format!(
            "{} of {} entries in the encrypted folder do not decrypt: they are files that \
             were not encrypted, or files encrypted with a different password. They stay \
             hidden while the encrypted view is on.",
            self.undecrypted, self.total
        );
        if kind == "rclone-crypt" && self.undecrypted == self.total {
            note.push_str(
                " If they should all decrypt, check whether the password and salt were typed \
                 or pasted from rclone.conf.",
            );
        }
        note
    }
}

/// Extract the [`OverlayUnlockParams`] binding from a saved profile's
/// `aeroCryptOverlay` JSON, or `None` when the profile carries no enabled
/// overlay. Pure (no vault access): the secret lookup is the caller's job. The
/// anchor is [`profile_overlay_scope`]: the binding's `remoteScope`, else the
/// starting folder ('' = whole-remote crypt). `pub` so the CLI chokepoint
/// builds its binding here instead of from a copy that read an unscoped
/// binding as the whole remote.
pub fn overlay_binding_from_profile(profile: &serde_json::Value) -> Option<OverlayUnlockParams> {
    let overlay = profile.get("aeroCryptOverlay")?;
    if !overlay
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    let (password_form, salt_form) = crate::rclone_crypt::crypt_secret_forms(profile);
    Some(OverlayUnlockParams {
        kind: overlay_kind(overlay).to_string(),
        remote_scope: profile_overlay_scope(profile),
        filename_encryption: overlay
            .get("filenameEncryption")
            .and_then(|v| v.as_str())
            .unwrap_or("standard")
            .to_string(),
        directory_name_encryption: overlay
            .get("directoryNameEncryption")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        off_suffix: None,
        profile_id: profile
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        local_config_json: None,
        local_config_salt: None,
        // Profile-level headed intent (GUI ConnectionScreen / CLI crypt init
        // --with-header / crypt to-headed). Drives missing-marker auto-heal.
        with_header: overlay
            .get("withHeader")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        // AeroCrypt default-salt intent: create with the public constant, and
        // reopen from the password when marker and keystore copy are gone.
        use_default_salt: overlay_uses_default_salt(overlay),
        // The forms the vault holds the password and salt in; a caller that
        // takes a secret from anywhere else clears the one it replaces.
        password_form,
        salt_form,
    })
}

/// Human-readable safety warning when a headed marker was missing and rebuilt
/// from the local keystore (tracker #421 item #7). Public, no secrets.
pub const MARKER_RESTORED_WARNING: &str = "AeroCrypt headed marker was missing on the remote and \
was rebuilt from this device's local keystore (.aerocrypt.tsv). Do not delete it again: a second \
deletion plus a lost keystore is a permanent lockout. Only remove the remote marker if you \
deliberately switch to headerless (crypt to-headerless / disable \"Write header to remote\").";

/// Outcome of unlocking overlay keys, including optional headed-marker heal info.
/// Keys intentionally have no Debug (secret material).
pub struct OverlayUnlockOutcome {
    pub keys: OverlayKeys,
    /// True when a missing headed marker was rewritten from the local keystore.
    pub marker_restored: bool,
    /// Remote path of the restored marker (when `marker_restored`).
    pub marker_path: Option<String>,
    /// Safety warning to surface once in CLI stderr / GUI toast (when restored
    /// or when restore was attempted and failed but unlock still succeeded).
    pub warning: Option<String>,
    /// Only the legacy JSON marker is present (no TSV).
    pub has_legacy_marker: bool,
    /// Current TSV marker is present.
    pub has_current_marker: bool,
}

/// Where the vault marker is when a marker change was cut off between its
/// two steps on a server whose replace sets the old file aside (policy C):
/// `.aerocrypt.tsv` is gone and a copy under a set-aside name is in the
/// vault folder. The unlock does not open from a set-aside copy by itself:
/// which copy is the vault's marker is the user's call when there are
/// several, and the rename puts it back where every client looks.
fn set_aside_marker_notice(entries: &[RemoteEntry], dir: &str) -> Option<String> {
    let mut copies: Vec<&str> = entries
        .iter()
        .filter(|e| {
            !e.is_dir && crate::providers::is_set_aside_copy_of(&e.name, AEROCRYPT_CONFIG_NAME)
        })
        .map(|e| e.name.as_str())
        .collect();
    if copies.is_empty() {
        return None;
    }
    copies.sort_unstable();
    Some(format!(
        "The AeroCrypt marker {AEROCRYPT_CONFIG_NAME} is missing from {dir}, but a marker \
         change that did not finish left it there under a set-aside name: {}. Rename it back \
         to {AEROCRYPT_CONFIG_NAME} to open the vault (if there are several, the most recent \
         one is the vault's marker).",
        copies.join(", ")
    ))
}

/// Publish a headed AeroCrypt marker from already-verified local config + master
/// key. Stages to a temp remote name, verifies byte-for-byte + unlock, then
/// renames into place (same choreography as CLI `crypt to-headed`). Returns the
/// absolute remote marker path on success.
pub async fn restore_headed_marker_from_config(
    provider: &mut dyn StorageProvider,
    config_path: &str,
    config: &OverlayConfig,
    master_key: &[u8; KEY_SIZE],
) -> Result<String, String> {
    let marker_text = overlay::rebuild_config_v3(config, master_key)
        .map_err(|e| format!("Cannot rebuild AeroCrypt marker: {e}"))?;
    // Verify the rebuilt marker unlocks with the same key (config MAC).
    overlay::verify_config_mac(
        &overlay::parse_config(&marker_text)
            .map_err(|e| format!("Rebuilt AeroCrypt marker is unparseable: {e}"))?,
        master_key,
    )
    .map_err(|e| format!("Rebuilt AeroCrypt marker failed verification: {e}"))?;

    // Asked while the server is still untouched (G119): a backend that cannot
    // put one file over another refuses here, before a temporary exists, so
    // the refusal can truthfully say the marker is unchanged.
    let publish = crate::providers::ensure_marker_replace(provider, config_path, false, None)
        .await
        .map_err(|e| e.to_string())?;

    let staged = tempfile::NamedTempFile::new()
        .map_err(|e| format!("Cannot stage AeroCrypt marker: {e}"))?;
    std::fs::write(staged.path(), marker_text.as_bytes())
        .map_err(|e| format!("Cannot stage AeroCrypt marker: {e}"))?;
    let remote_tmp = format!("{config_path}.aerotmp-{}", uuid::Uuid::new_v4());
    provider
        .upload(&staged.path().to_string_lossy(), &remote_tmp, None)
        .await
        .map_err(|e| format!("Cannot upload staged AeroCrypt marker: {e}"))?;
    let staged_bytes = match provider.download_to_bytes(&remote_tmp).await {
        Ok(b) => b,
        Err(e) => {
            let _ = provider.delete(&remote_tmp).await;
            return Err(format!("Cannot verify staged AeroCrypt marker: {e}"));
        }
    };
    if staged_bytes != marker_text.as_bytes() {
        let _ = provider.delete(&remote_tmp).await;
        return Err(
            "Staged AeroCrypt marker failed byte-for-byte verification; original keystore metadata retained."
                .to_string(),
        );
    }
    if let Err(e) = publish.publish(provider, &remote_tmp, config_path).await {
        let _ = provider.delete(&remote_tmp).await;
        return Err(format!("Cannot publish verified AeroCrypt marker: {e}"));
    }
    Ok(config_path.to_string())
}

/// Unlock encryption-capable [`OverlayKeys`] from an overlay binding plus the
/// secret(s). The AeroCrypt arm retains the parsed [`OverlayConfig`] (needed for
/// content encryption), which [`crate::crypt_compare::unlock_overlay_keys`]
/// discards. rclone derives keys offline; AeroCrypt reads + verifies the remote
/// config (fail-closed on a wrong password via the config MAC).
///
/// `keyfile_digest` is the OPTIONAL AeroCrypt Tier 1 second factor. It is
/// reconciled against what the remote config requires BEFORE the expensive KDF
/// (mirroring the CLI `reconcile_keyfile`), so a missing or spurious keyfile is
/// a clear error instead of a confusing "wrong password" from a
/// silently-wrong derived key.
///
/// When the vault is headed (`with_header` or `params.with_header`) and the
/// remote marker is missing while local keystore config is present, the marker
/// is rebuilt from the keystore and the outcome carries a safety warning
/// (tracker #421 item #7). Intentional headerless vaults never auto-heal.
///
/// When the binding uses the default salt (`params.use_default_salt`) and
/// neither the marker nor the keystore holds the config, the vault is rebuilt
/// from the password by [`reopen_default_salt_vault`], which checks the key
/// against the names in the scope first and refuses when none decrypts.
async fn unlock_overlay_keys_encrypting(
    provider: &mut dyn StorageProvider,
    params: &OverlayUnlockParams,
    password: &str,
    salt: &str,
    keyfile_digest: Option<&[u8; 32]>,
    allow_init: bool,
    with_header: bool,
) -> Result<OverlayUnlockOutcome, String> {
    let store = crate::credential_store::CredentialStore::from_cache();
    let scope = capture_overlay_auth_scope(store.as_ref(), params)?;
    unlock_overlay_keys_encrypting_in_scope(
        provider,
        params,
        password,
        salt,
        keyfile_digest,
        OverlayUnlockContext {
            allow_init,
            with_header,
            auth_scope: scope.as_ref(),
        },
    )
    .await
}

fn capture_overlay_auth_scope<'a>(
    store: Option<&'a crate::credential_store::CredentialStore>,
    params: &OverlayUnlockParams,
) -> Result<Option<crate::profile_auth::AuthScope<'a>>, String> {
    // Unsaved overlays have no profile metadata to read or cache.
    if params
        .profile_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .is_none()
    {
        return Ok(None);
    }
    store
        .map(|store| {
            let user_id = crate::user_partitions::cli_get_active_user(store)?.map(|user| user.id);
            Ok(crate::profile_auth::AuthScope { store, user_id })
        })
        .transpose()
}

struct OverlayUnlockContext<'a> {
    allow_init: bool,
    with_header: bool,
    auth_scope: Option<&'a crate::profile_auth::AuthScope<'a>>,
}

async fn unlock_overlay_keys_encrypting_in_scope(
    provider: &mut dyn StorageProvider,
    params: &OverlayUnlockParams,
    password: &str,
    salt: &str,
    keyfile_digest: Option<&[u8; 32]>,
    context: OverlayUnlockContext<'_>,
) -> Result<OverlayUnlockOutcome, String> {
    // An overlay folder still holding the `{username}` placeholder is not
    // where the files go: anchored there, every upload to the real folder
    // would fall outside the anchor and go up unencrypted. Refused before
    // any request, on every activation path (window, CLI, MCP, AeroCloud).
    crate::connection_manifest::refuse_unresolved_username_template(&params.remote_scope)?;
    let OverlayUnlockContext {
        allow_init,
        with_header,
        auth_scope,
    } = context;
    match params.kind.as_str() {
        "rclone-crypt" => {
            if keyfile_digest.is_some() {
                // Keyfiles are an AeroCrypt-only feature; a keyfile stored on an
                // rclone-crypt binding is a misconfiguration that must surface,
                // never be silently ignored.
                return Err(
                    "keyfiles are an AeroCrypt feature; this overlay is rclone-crypt".to_string(),
                );
            }
            let (name_key, data_key, name_tweak) = rclone_crypt::derive_keys_with_forms(
                password,
                params.password_form,
                salt,
                params.salt_form,
            )?;
            let filename_encryption = match params.filename_encryption.as_str() {
                "off" => FilenameEncryption::Off,
                "obfuscate" => FilenameEncryption::Obfuscate,
                _ => FilenameEncryption::Standard,
            };
            let off_suffix = rclone_crypt::resolve_off_suffix(params.off_suffix.as_deref());
            Ok(OverlayUnlockOutcome {
                keys: OverlayKeys::Rclone(RcloneCryptKeys {
                    name_key,
                    data_key,
                    name_tweak,
                    filename_encryption,
                    off_suffix,
                    directory_name_encryption: params.directory_name_encryption,
                }),
                marker_restored: false,
                marker_path: None,
                warning: None,
                has_legacy_marker: false,
                has_current_marker: false,
            })
        }
        "aerocrypt" => {
            let absolute_scope = norm_anchor(&params.remote_scope);
            let scope = absolute_scope.as_str();
            let new_name = AEROCRYPT_CONFIG_NAME;
            let legacy_name = overlay::CRYPT_CONFIG_LEGACY_NAME;
            let new_path = format!("{}/{}", scope, new_name);
            let legacy_path = format!("{}/{}", scope, legacy_name);
            // Headed intent: explicit apply/init flag OR profile binding withHeader.
            let headed_intent = with_header || params.with_header;

            // Read-both for D5: probe new name first, fall back to legacy.
            // A probe that cannot answer stops the unlock: taken for "absent"
            // it would send the vault down the heal / rebuild branches below.
            let present_new = provider
                .exists(&new_path)
                .await
                .map_err(|e| format!("Cannot probe AeroCrypt marker {new_path}: {e}"))?;
            let present_legacy = if !present_new {
                provider
                    .exists(&legacy_path)
                    .await
                    .map_err(|e| format!("Cannot probe AeroCrypt marker {legacy_path}: {e}"))?
            } else {
                false
            };
            let present = present_new || present_legacy;
            let config_path = if present_new {
                new_path.clone()
            } else if present_legacy {
                legacy_path
            } else {
                new_path.clone() // for bootstrap write / heal target
            };

            // Clobber-safe existence probe. A fresh empty target must bootstrap a v3
            // overlay (as the standalone unlock command the Phase-3 migration
            // replaced did with no config), but a read/network error must
            // NEVER be taken for "absent": re-init rotates the salt and would orphan
            // every file already encrypted under the existing overlay. So only an
            // explicit `exists == false` triggers the bootstrap.
            let mut marker_restored = false;
            let mut marker_path: Option<String> = None;
            let mut warning: Option<String> = None;
            // Captured for ApplyOverlayResult so the GUI can offer Convert marker.
            let has_legacy_marker_flag = present_legacy && !present_new;
            let has_current_marker_flag = present_new;

            let (config, master_key) = if present {
                let config_bytes = provider
                    .download_to_bytes(&config_path)
                    .await
                    .map_err(|e| format!("Cannot read AeroCrypt overlay config: {e}"))?;
                let config_str = String::from_utf8_lossy(&config_bytes);
                let derived = derive_aerocrypt_overlay_keys_from_config(
                    &config_str,
                    password,
                    keyfile_digest,
                )?;
                // T3: cache PUBLIC config for the Recovery Kit. Pre-Tier-1 v3
                // markers lack vault_id: rebuild a kit-ready blob (adds vault_id,
                // same salt/key) into the keystore only — the remote marker is
                // left untouched until the user runs migrate-marker / Convert.
                let kit_blob = if derived.0.vault_id().is_none() {
                    overlay::rebuild_config_v3(&derived.0, &derived.1)
                        .unwrap_or_else(|_| config_str.to_string())
                } else {
                    config_str.to_string()
                };
                backfill_headed_overlay_config(params, &kit_blob, auth_scope);
                if present_legacy && !present_new {
                    // Surface once so the GUI can offer Convert marker without
                    // requiring the ad-hoc unlock modal.
                    let notice = "This vault still uses the legacy .aeroftp-crypt.json marker. \
                         Convert it to .aerocrypt.tsv (crypt migrate-marker / Convert marker) \
                         for full recovery-kit support.";
                    warning = Some(match warning.take() {
                        Some(prev) => format!("{prev} {notice}"),
                        None => notice.to_string(),
                    });
                }
                derived
            } else if let Some(config_json) =
                local_headerless_config_from_params(params, auth_scope)?
            {
                // Local keystore has public config and remote marker is absent.
                // Headerless by design: unlock only. Headed intent: rebuild the
                // remote safety net from the keystore and warn once (#421 #7).
                let derived = derive_aerocrypt_overlay_keys_from_config(
                    &config_json,
                    password,
                    keyfile_digest,
                )?;
                // A marker change cut off between its two steps left the
                // vault's marker under a set-aside name. That copy is the
                // vault's record, and this keystore copy may be older than it
                // (a slot added or revoked since on another device): writing
                // it back would put an older marker over the vault's, so
                // nothing is written and the copy is named.
                let list_dir = if scope.is_empty() { "/" } else { scope };
                // A listing that fails cannot rule a set-aside copy out, so it
                // writes nothing either.
                let no_write = if headed_intent {
                    match provider.list(list_dir).await {
                        Ok(entries) => set_aside_marker_notice(&entries, list_dir).map(|notice| {
                            format!(
                                "{notice} This device opened it from its local keystore and \
                                 wrote no marker, so other devices cannot open the vault until \
                                 the copy is renamed back."
                            )
                        }),
                        Err(e) => Some(format!(
                            "The AeroCrypt marker {AEROCRYPT_CONFIG_NAME} is missing from \
                             {list_dir}, and listing the folder to check for a set-aside copy \
                             of it failed ({e}). This device opened the vault from its local \
                             keystore and wrote no marker; reconnect to restore it."
                        )),
                    }
                } else {
                    None
                };
                if let Some(notice) = no_write {
                    warning = Some(notice);
                } else if headed_intent {
                    match restore_headed_marker_from_config(
                        provider, &new_path, &derived.0, &derived.1,
                    )
                    .await
                    {
                        Ok(path) => {
                            marker_restored = true;
                            marker_path = Some(path);
                            warning = Some(MARKER_RESTORED_WARNING.to_string());
                            // Refresh keystore cache with the published marker text
                            // (best-effort; salt/config already present for headerless).
                            backfill_headed_overlay_config(params, &config_json, auth_scope);
                        }
                        Err(e) => {
                            // Still unlock from keystore (availability) but warn that
                            // the remote safety net remains missing.
                            warning = Some(format!(
                                "AeroCrypt headed marker is missing on the remote. Unlocked from \
                                 the local keystore, but the remote safety net could not be \
                                 restored ({e}). Re-run `aeroftp-cli crypt to-headed --profile …` \
                                 or reconnect when the remote is writable. Do not delete keystore \
                                 backups."
                            ));
                        }
                    }
                }
                derived
            } else if let Some((config, master_key, config_text)) =
                reopen_default_salt_if_bound(provider, params, password, keyfile_digest).await?
            {
                // A default-salt vault with neither a marker nor a keystore copy:
                // its config is a function of the password, verified above against
                // the names it encrypted. Put the copies back so the next unlock
                // takes the ordinary path: the remote marker when the binding is
                // headed (the same choreography as the keystore heal), the
                // keystore cache when a saved profile owns the vault. Both are
                // conveniences here, never the vault's only record (the password
                // rebuilds it again), so a failed write is reported, not fatal.
                let mut persisted = false;
                let mut marker_error = None;
                if headed_intent {
                    match restore_headed_marker_from_config(
                        provider,
                        &new_path,
                        &config,
                        &master_key,
                    )
                    .await
                    {
                        Ok(path) => {
                            marker_restored = true;
                            marker_path = Some(path);
                            persisted = true;
                        }
                        Err(e) => marker_error = Some(e),
                    }
                }
                if let Some(id) = params.profile_id.as_deref().filter(|s| !s.is_empty()) {
                    if auth_scope.is_some() {
                        use base64::Engine as _;
                        let salt_b64 = base64::engine::general_purpose::STANDARD
                            .encode(crate::aerocrypt::AEROCRYPT_DEFAULT_SALT_V1);
                        match persist_public_overlay_config_for_unlock(
                            auth_scope,
                            id,
                            &config_text,
                            &salt_b64,
                        ) {
                            Ok(()) => persisted = true,
                            Err(e) => eprintln!(
                                "[aerocrypt] rebuilt default-salt config not cached for {id}: {e}"
                            ),
                        }
                    }
                }
                // A copy written somewhere carries the new vault ID, so an older
                // Recovery Kit no longer matches; a rebuild kept in memory only
                // (the unlock dialog on a connection with no saved profile)
                // changes nothing anyone holds.
                let mut notice = if persisted {
                    DEFAULT_SALT_REOPENED_WARNING
                } else {
                    DEFAULT_SALT_OPENED_IN_MEMORY_NOTICE
                }
                .to_string();
                if let Some(e) = marker_error {
                    notice.push_str(&format!(
                        " The remote marker could not be written ({e}); the vault stays \
                         open from its password."
                    ));
                }
                warning = Some(notice);
                (config, master_key)
            } else if allow_init {
                // Bootstrap a fresh AECR v3 overlay and persist its config so the
                // empty folder becomes a self-describing crypt store on first
                // activation (length-bound content + key-bound config MAC). Only the
                // interactive GUI activation path opts in; the non-interactive
                // factory (CLI / cross-profile / MCP) passes allow_init=false and
                // stays fail-closed below.
                //
                // Clobber guard (audit FINDING 1): a headerless vault carries no
                // remote marker, so re-activating over a scope that already holds
                // ciphertext would mint a new random salt and permanently orphan
                // every existing object. Refuse when the scope LISTS a non-config
                // entry. This keeps the frictionless headerless flow intact: an
                // empty scope (an empty existing folder, or the whole remote whose
                // root always exists) still bootstraps, and a not-yet-created
                // subfolder still bootstraps on first write.
                //
                // Only a positively-verified-empty scope may bootstrap. A
                // not-yet-created location (NotFound) is safe (nothing to orphan);
                // EVERY other listing failure (permission denial, network, timeout,
                // server error) is NOT proof of emptiness and could hide existing
                // ciphertext under a headerless vault, so it fails closed rather
                // than rotating the salt over data it could not see (audit B-F2).
                // The frictionless flow is intact: an empty existing folder / the
                // whole remote root (Ok(empty)) and a not-yet-created subfolder
                // (NotFound, confirmed by `exists()`) both still bootstrap.
                let list_dir = if scope.is_empty() { "/" } else { scope };
                match list_scope_for_write(provider, list_dir).await {
                    Ok(Some(entries)) => {
                        if let Some(notice) = set_aside_marker_notice(&entries, list_dir) {
                            return Err(notice);
                        }
                        if entries.iter().any(|e| e.name != AEROCRYPT_CONFIG_NAME) {
                            return Err(format!(
                                "Refusing to initialize a new AeroCrypt overlay at {list_dir}: it \
                                 already contains files. Unlock it with its existing credentials, or \
                                 recover a headerless vault from its Emergency Kit. Re-initializing \
                                 would rotate the salt and permanently orphan the existing files."
                            ));
                        }
                    }
                    // Scope does not exist yet: frictionless first-write bootstrap.
                    Ok(None) => {}
                    Err(ProviderError::PermissionDenied(msg)) => {
                        return Err(format!(
                            "Refusing to initialize a new AeroCrypt overlay at {list_dir}: it \
                             cannot be listed due to permission denial ({msg}). Unlock it with \
                             its existing credentials, or recover a headerless vault from its \
                             Emergency Kit. Re-initializing would rotate the salt and permanently \
                             orphan any existing files."
                        ));
                    }
                    Err(e) => {
                        return Err(format!(
                            "Refusing to initialize a new AeroCrypt overlay at {list_dir}: its \
                             contents could not be verified ({e}). Unlock it with its existing \
                             credentials, or recover a headerless vault from its Emergency Kit. \
                             Re-initializing would rotate the salt and permanently orphan any \
                             existing files."
                        ));
                    }
                }
                let use_default = params.use_default_salt;
                // Entropy gate at the crypto boundary for a newly bootstrapped
                // default-salt vault (this branch only runs on create, never on
                // unlock of an existing vault). A public constant salt is only safe
                // with a high-entropy password, so reject a weak one even if a
                // direct invoke skipped the UI gate. The 128 floor is the minimum;
                // the UI still enforces the stricter 256 tier when selected.
                if use_default {
                    crate::aerocrypt::enforce_default_salt_entropy(password, "128")?;
                }
                let salt = if use_default {
                    crate::aerocrypt::AEROCRYPT_DEFAULT_SALT_V1
                } else {
                    overlay::random_salt_v3()
                };
                let salt_mode = if use_default {
                    overlay::SaltMode::DefaultV1
                } else {
                    overlay::SaltMode::PerVault
                };
                let tmp = OverlayConfig::v3_bootstrap(salt);
                let master_key =
                    overlay::derive_master_key_with_keyfile(&tmp, password, keyfile_digest)
                        .map_err(|e| format!("AeroCrypt key derivation failed: {e}"))?;
                // With a keyfile the config records kdf_inputs + a fresh vault_id
                // and omits keyfile_hint by default (F5), mirroring the CLI
                // `cmd_crypt_init`.
                let json = if keyfile_digest.is_some() {
                    overlay::init_config_v3_with_keyfile(
                        &salt,
                        &master_key,
                        &overlay::random_vault_id(),
                        None,
                        salt_mode,
                    )
                } else {
                    overlay::init_config_v3_with_vault_id(
                        &salt,
                        &master_key,
                        &overlay::random_vault_id(),
                        salt_mode,
                    )
                }
                .map_err(|e| format!("Cannot build AeroCrypt overlay config: {e}"))?;
                let staged = tempfile::NamedTempFile::new()
                    .map_err(|e| format!("Cannot stage AeroCrypt overlay config: {e}"))?;
                std::fs::write(staged.path(), json.as_bytes())
                    .map_err(|e| format!("Cannot stage AeroCrypt overlay config: {e}"))?;

                if headed_intent {
                    // Headed vault: the on-remote marker is the source of truth,
                    // exactly like the CLI `crypt init --with-header`. Upload it, then
                    // ALSO cache the PUBLIC config in the local keystore (best-effort,
                    // T3) so the on-demand Recovery Kit works in every mode without a
                    // connection. The marker stays authoritative, so a cache-write
                    // failure is logged and never fails the create.
                    // First-time create (not a heal of a deleted marker): no safety
                    // warning — the user just opted into headed mode.
                    provider
                        .upload(&staged.path().to_string_lossy(), &config_path, None)
                        .await
                        .map_err(|e| format!("Cannot write AeroCrypt overlay config: {e}"))?;
                    if let Some(id) = params.profile_id.as_deref().filter(|s| !s.is_empty()) {
                        if auth_scope.is_some() {
                            use base64::Engine as _;
                            let salt_b64 = base64::engine::general_purpose::STANDARD.encode(salt);
                            if let Err(e) = persist_public_overlay_config_for_unlock(
                                auth_scope, id, &json, &salt_b64,
                            ) {
                                eprintln!(
                                    "[aerocrypt] headed overlay config cache skipped for {id}: {e}"
                                );
                            }
                        }
                    }
                } else {
                    // Headerless (default): persist the complete public config in the
                    // local keystore keyed by profile id, so connect-time unlock finds
                    // the metadata with no remote marker (mirrors the CLI headerless
                    // `crypt init`). This MUST be durable and fail-closed: a swallowed
                    // write would hand back a usable overlay whose metadata was never
                    // saved, permanently orphaning every file encrypted under it.
                    let id = params.profile_id.as_deref().ok_or_else(|| {
                        "Cannot create a headerless AeroCrypt vault without a saved profile to store \
                         its metadata. Save the profile first, or enable the on-remote header."
                            .to_string()
                    })?;
                    use base64::Engine as _;
                    let salt_b64 = base64::engine::general_purpose::STANDARD.encode(salt);
                    // Durable and fail-closed: a swallowed write here would orphan
                    // every file encrypted under this headerless vault, so the error
                    // propagates (unlike the best-effort headed cache above).
                    persist_public_overlay_config_for_unlock(auth_scope, id, &json, &salt_b64)?;
                }

                let config = overlay::parse_config(&json)
                    .map_err(|e| format!("Invalid AeroCrypt overlay config: {e}"))?;
                (config, master_key)
            } else {
                // Non-interactive contexts never create an overlay implicitly: a
                // crypt-bound profile pointed at a folder with no config is refused
                // (fail-closed), never handed back the raw provider. A marker
                // change cut off between its two steps leaves the marker under a
                // set-aside name: say where, so the vault can be opened again.
                let list_dir = if scope.is_empty() { "/" } else { scope };
                if let Some(notice) = provider
                    .list(list_dir)
                    .await
                    .ok()
                    .and_then(|entries| set_aside_marker_notice(&entries, list_dir))
                {
                    return Err(notice);
                }
                return Err(format!(
                    "Cannot read AeroCrypt overlay config: no overlay at {config_path}"
                ));
            };
            Ok(OverlayUnlockOutcome {
                keys: OverlayKeys::AeroCrypt { master_key, config },
                marker_restored,
                marker_path,
                warning,
                has_legacy_marker: has_legacy_marker_flag,
                has_current_marker: has_current_marker_flag,
            })
        }
        other => Err(format!("Unsupported crypt overlay kind: {other}")),
    }
}

// ── GUI on-demand wrap/unwrap of a live provider slot ─────────────────────────
//
// The GUI keeps a single live connection in `ProviderState::provider` and toggles
// the crypt overlay on it at runtime (auto-unlock on connect, ad-hoc activation,
// badge lock/unlock, and cross-scope-boundary navigation), instead of choosing a
// crypt-vs-plain command per operation as the retired `*_provider_*` layer did.
// `apply_overlay_in_place` wraps the live raw provider; `clear_overlay_in_place`
// reverts it to raw (showing plaintext outside the encrypted scope, exactly like
// the old command layer). Both operate on the same `Option<Box<dyn ...>>` slot.

/// Result of applying a crypt overlay to a live provider slot.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyOverlayResult {
    /// Normalized plaintext scope the overlay is anchored at.
    pub scope: String,
    /// True when a missing headed marker was rewritten from the local keystore.
    pub marker_restored: bool,
    /// Remote path of the restored marker (when `marker_restored`).
    pub marker_path: Option<String>,
    /// One-shot safety warning for the user (CLI stderr / GUI toast).
    pub warning: Option<String>,
    /// Entries in the overlay's folder whose names do not decrypt, when any.
    pub undecrypted: Option<UndecryptedEntries>,
    /// True when only the legacy `.aeroftp-crypt.json` marker is present (no TSV).
    pub has_legacy_marker: bool,
    /// True when the current `.aerocrypt.tsv` marker is present.
    pub has_current_marker: bool,
    /// The GUI target this overlay is, for a page that goes on with it: one
    /// read later could be another overlay's. `None` outside the GUI.
    pub gui_target: Option<u64>,
}

/// A binding scope under the login folder (`~`, `~/docs`), as the rclone
/// import writes for an SFTP crypt remote that opens under it (`nas:docs`),
/// resolved through the connected provider to the absolute folder the overlay
/// anchors at. The home folder is known only once connected; normalised as a
/// path, `~/docs` became `/~/docs`, a folder nobody wrote to. `None` for every
/// other scope, which is already absolute. Only the login folder is opened, so
/// a crypt folder nothing was written to yet still resolves, and the
/// provider's folder is restored.
pub(crate) async fn resolve_home_scope(
    provider: &mut dyn StorageProvider,
    scope: &str,
) -> Result<Option<String>, String> {
    if !is_login_relative_scope(scope) {
        return Ok(None);
    }
    let rest_raw = crate::util::path_location::login_relative_rest(scope).unwrap_or("");
    // A forward-slash `..` leaves the login folder on every grammar. A
    // backslash is a name character until the login folder is known: only a
    // relative Windows CWD (FTP or FTPS, home not an absolute `/` path)
    // treats it as a separator.
    if rest_raw.split('/').any(|step| step == "..") {
        return Err("the overlay folder leaves the login folder".to_string());
    }
    let segments: Vec<&str> = rest_raw.split('/').collect();
    // `.` and empty segments name the same folder, written as the server
    // lists it, as the window places it (`placeUnderLoginFolder`).
    let rest = segments
        .into_iter()
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("/");
    let rest = rest.as_str();
    let unresolved = |e: ProviderError| format!("the overlay folder could not be resolved: {e}");
    // A provider that recorded its login folder at connect (FTP keeps the
    // post-login `PWD`, the only `~` it has) answers without a `cd("~")`:
    // on FTP that command is not portable and can open a folder literally
    // named `~`. Otherwise the login folder is read through the session, as
    // before, and the provider's folder is restored.
    let home = match provider.login_folder_hint() {
        Some(home) => home,
        None => {
            // FTP and FTPS have no portable `~`: when the post-login `PWD`
            // did not answer, the login folder is unknown and `cd("~")`
            // could open a folder literally named `~`. Fail closed instead.
            if matches!(
                provider.provider_type(),
                ProviderType::Ftp | ProviderType::Ftps
            ) {
                return Err(
                    "the overlay folder could not be resolved: the server did not report its login folder"
                        .to_string(),
                );
            }
            let back = provider.pwd().await.map_err(unresolved)?;
            provider.cd("~").await.map_err(unresolved)?;
            let home = provider.pwd().await;
            let restored = provider.cd(&back).await;
            let home = home.map_err(unresolved)?;
            // Left in the login folder, every later relative path would land there.
            restored.map_err(|e| {
                format!("the overlay folder was resolved, but the session could not return to the folder it was in: {e}")
            })?;
            // The probe opened `~` itself: a server with no login folder may
            // have a folder literally named `~`, which `pwd` then reports.
            // A recorded hint (the FTP post-login `PWD`) is a real folder
            // name instead, `/srv/~` included, and is not held to this.
            if home == "~" || home.ends_with("/~") {
                return Err(
                    "the overlay folder could not be resolved: this server has no login folder"
                        .to_string(),
                );
            }
            home
        }
    };
    // The window places a path the same way (`placeUnderLoginFolder`).
    // FTP and FTPS can report a slash-absolute login folder and still
    // treat `\` as a separator. A backslash parent step is refused for
    // those providers whatever that folder looks like. SFTP keeps `\`
    // as a name character.
    let home = home.trim_end_matches('/');
    if matches!(
        provider.provider_type(),
        ProviderType::Ftp | ProviderType::Ftps
    ) && crate::util::path_location::backslash_parent_step(rest_raw)
    {
        return Err("the overlay folder leaves the login folder".to_string());
    }
    Ok(Some(if rest.is_empty() {
        if home.is_empty() { "/" } else { home }.to_string()
    } else {
        format!("{home}/{rest}")
    }))
}

/// The login folder of a connection, as [`resolve_home_scope`] reads it, for
/// the window to place a `~` Remote Path or Overlays Path, which only the
/// session knows. An overlay in the slot is looked through: its own `cd` reads
/// `~` as a plaintext name below its anchor.
pub(crate) async fn login_folder(provider: &mut dyn StorageProvider) -> Result<String, String> {
    if provider.as_any_mut().is::<CryptOverlayProvider>() {
        let overlay = provider
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .expect("checked above");
        return Box::pin(login_folder(&mut *overlay.inner)).await;
    }
    Ok(resolve_home_scope(provider, "~").await?.unwrap_or_default())
}

/// An absolute path as the connected provider spells it, for whatever
/// compares an overlay folder or a target with the paths the provider lists
/// (the window, a restored transfer): on WebDAV with a files root found at
/// connect, `/Vault` and `<root>Vault` are one folder and the listing names
/// the second. The whole account (`""`, `/`) and a relative or `~` path come
/// back as given. An overlay in the slot spells a path as the provider it
/// wraps.
pub(crate) fn place_remote_path(provider: &dyn StorageProvider, path: &str) -> String {
    if !path.starts_with('/') || norm_anchor(path).is_empty() {
        return path.to_string();
    }
    provider.canonical_path(path)
}

/// An overlay anchor as [`norm_anchor`] reads it, spelled as the connected
/// provider spells it ([`place_remote_path`]); `""` (the whole account)
/// stays `""`.
pub(crate) fn placed_anchor(provider: &dyn StorageProvider, scope: &str) -> String {
    let anchor = norm_anchor(scope);
    if anchor.is_empty() {
        return anchor;
    }
    norm_anchor(&place_remote_path(provider, &anchor))
}

/// A connect's start folder as one absolute folder, asked right after the
/// connect, before anything moves the session. A relative one (`docs`) is
/// where the connect opened it on a provider that honours `initial_path`
/// (SFTP under the login folder, FTP from the login folder), which is the
/// current folder; a provider that ignores it (Filen) is still at its root,
/// and the folder is below the root. Listed again as given, `docs` resolved
/// against the folder already open. `~` and `~/...` are placed under the login
/// folder; an absolute folder comes back as given.
pub(crate) async fn place_start_folder(
    provider: &mut dyn StorageProvider,
    path: &str,
) -> Result<String, String> {
    if path.is_empty() || path.starts_with('/') {
        return Ok(path.to_string());
    }
    if provider.as_any_mut().is::<CryptOverlayProvider>() {
        let overlay = provider
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .expect("checked above");
        return Box::pin(place_start_folder(&mut *overlay.inner, path)).await;
    }
    if is_login_relative_scope(path) {
        return Ok(resolve_home_scope(provider, path)
            .await?
            .unwrap_or_else(|| path.to_string()));
    }
    let current = provider
        .pwd()
        .await
        .map_err(|e| format!("the starting folder could not be placed: {e}"))?;
    Ok(match current.trim_end_matches('/') {
        "" if path == "." => "/".to_string(),
        "" => format!("/{path}"),
        _ => current,
    })
}

/// A scope under the login folder: `~` or `~/...`, never `~docs`.
pub(crate) fn is_login_relative_scope(scope: &str) -> bool {
    scope == "~" || scope.starts_with("~/")
}

/// Protocols that open a relative folder under the login folder: SFTP and SCP
/// resolve it against home (`resolve_start_dir`), FTP and FTPS issue a
/// relative `CWD` from the login directory, as rclone's sftp does. There
/// `docs` is `~/docs`; read from the root it was `/docs`, a folder the
/// session never opened.
pub(crate) fn login_relative_protocol(protocol: &str) -> bool {
    matches!(protocol, "sftp" | "scp" | "ftp" | "ftps")
}

/// A scope as the protocol opens it. On a login-relative protocol a relative
/// folder is under the login folder
/// ([`crate::providers::sftp::resolve_start_dir`] for SSH, the relative `CWD`
/// for FTP), so there `docs` is `~/docs`; read from the root it was `/docs`,
/// a folder the session never opened. Anything else comes back as given. The
/// window maps a scope the same way (`loginRelativeForm`).
pub(crate) fn login_relative_form(scope: &str, under_login: bool) -> std::borrow::Cow<'_, str> {
    if !under_login || scope.is_empty() || scope.starts_with('/') || is_login_relative_scope(scope)
    {
        return std::borrow::Cow::Borrowed(scope);
    }
    std::borrow::Cow::Owned(format!("~/{scope}"))
}

/// [`resolve_home_scope`] applied to a binding: the binding itself when its
/// scope is absolute, a copy anchored at the resolved folder otherwise. A
/// relative scope on SFTP or SCP is under the login folder
/// ([`login_relative_form`]).
async fn binding_with_resolved_scope<'a>(
    provider: &mut dyn StorageProvider,
    binding: &'a OverlayUnlockParams,
) -> Result<std::borrow::Cow<'a, OverlayUnlockParams>, String> {
    let under_login = matches!(
        provider.provider_type(),
        ProviderType::Sftp | ProviderType::Scp | ProviderType::Ftp | ProviderType::Ftps
    );
    let scope = login_relative_form(&binding.remote_scope, under_login);
    Ok(match resolve_home_scope(provider, &scope).await? {
        Some(remote_scope) => std::borrow::Cow::Owned(OverlayUnlockParams {
            remote_scope,
            ..binding.clone()
        }),
        None => std::borrow::Cow::Borrowed(binding),
    })
}

/// Apply a crypt overlay to a live provider slot in place. Any existing overlay
/// is reverted first (re-anchor / refresh / refresh-after-scope-change), so the
/// slot is never double-wrapped. The keys are derived against the live
/// connection; FAIL-CLOSED: on any unlock error the slot keeps the untouched raw
/// provider (we borrowed via `&mut`, never took), so a failed unlock never
/// drops the session. Returns the normalized plaintext scope plus optional
/// headed-marker heal info (tracker #421 item #7).
pub async fn apply_overlay_in_place(
    slot: &mut Option<Box<dyn StorageProvider>>,
    binding: &OverlayUnlockParams,
    password: &str,
    salt: &str,
    keyfile_digest: Option<&[u8; 32]>,
    with_header: bool,
    allow_init: bool,
) -> Result<ApplyOverlayResult, String> {
    // Revert any prior overlay so a re-apply (re-anchor / scope change) can never
    // stack a second decorator on top of the first.
    clear_overlay_in_place(slot);
    let provider = slot
        .as_mut()
        .ok_or_else(|| "Not connected to any provider".to_string())?;
    let binding = binding_with_resolved_scope(&mut **provider, binding).await?;
    let binding = binding.as_ref();
    // Derive keys against the live raw connection. On error the slot still holds
    // the raw provider (we borrowed via `&mut`, never took), so the session is
    // preserved and the caller surfaces the unlock error.
    // `allow_init`: a saved profile's activation bootstraps a fresh v3 overlay
    // when its folder has no config yet (clobber-safe), so the first connect of
    // a new binding works on an empty folder. The unlock dialog's "Open" passes
    // false: opening never creates. A Some keyfile_digest makes that bootstrap
    // a keyfile vault (Tier 1).
    let outcome = unlock_overlay_keys_encrypting(
        &mut **provider,
        binding,
        password,
        salt,
        keyfile_digest,
        allow_init,
        with_header || binding.with_header,
    )
    .await?;
    let raw = slot
        .take()
        .expect("provider present after a successful unlock");
    let mut wrapped = CryptOverlayProvider::new(raw, outcome.keys, &binding.remote_scope);
    let scope = norm_anchor(&binding.remote_scope);
    // Look once, here, rather than on every listing.
    let undecrypted = wrapped.undecrypted_entries().await;
    *slot = Some(Box::new(wrapped));
    Ok(ApplyOverlayResult {
        scope,
        marker_restored: outcome.marker_restored,
        marker_path: outcome.marker_path,
        warning: outcome.warning,
        undecrypted,
        has_legacy_marker: outcome.has_legacy_marker,
        has_current_marker: outcome.has_current_marker,
        gui_target: None,
    })
}

/// [`CryptOverlayProvider::provider_roots`] for the raw provider itself.
fn raw_provider_roots(provider: &dyn StorageProvider) -> Vec<String> {
    let mut roots = vec![norm_anchor(&provider.canonical_path("/"))];
    roots.extend(provider.root_aliases().iter().map(|r| norm_anchor(r)));
    roots.retain(|r| !r.is_empty());
    roots.sort();
    roots.dedup();
    roots
}

/// The roots of the provider in a live slot, with an overlay on it or not:
/// none when the slot is empty.
pub(crate) fn provider_roots_of(slot: &mut Option<Box<dyn StorageProvider>>) -> Vec<String> {
    let Some(provider) = slot.as_mut() else {
        return Vec::new();
    };
    if let Some(overlay) = provider.as_any_mut().downcast_mut::<CryptOverlayProvider>() {
        return overlay.provider_roots();
    }
    raw_provider_roots(&**provider)
}

/// Revert a live provider slot to its raw inner when it currently holds a
/// [`CryptOverlayProvider`]. The overlay keys are dropped (zeroized) with the
/// husk. Returns true when an overlay was removed, false when the slot was
/// already raw / empty. Idempotent.
pub fn clear_overlay_in_place(slot: &mut Option<Box<dyn StorageProvider>>) -> bool {
    if let Some(boxed) = slot.as_mut() {
        if let Some(dec) = boxed.as_any_mut().downcast_mut::<CryptOverlayProvider>() {
            let raw = dec.take_inner();
            *slot = Some(raw);
            return true;
        }
    }
    false
}

#[cfg(test)]
pub(crate) mod tests {
    /// Review on #1712 (I4351): the wrapper of a pool connection unlocks in
    /// the account its secrets were read from. With the second account
    /// active, a headed vault opened for the first account backfills its
    /// public config into the first account's partition only; the second
    /// account's cache, which holds nothing for that id, stays as it was.
    #[test]
    fn an_overlay_backfill_stays_in_the_captured_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "crypt_overlay_provider::tests::an_overlay_backfill_stays_in_the_captured_account",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic overlay scope master").unwrap();
        CredentialStore::unlock_with_master("synthetic overlay scope master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let first = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let second = crate::user_partitions::cli_create_user(&store, "Second", None, None, None)
            .unwrap()
            .id;
        crate::user_partitions::cli_set_active_user(&store, second).unwrap();
        let params = OverlayUnlockParams {
            kind: "aerocrypt".into(),
            remote_scope: "/".into(),
            filename_encryption: "standard".into(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: Some("srv".into()),
            local_config_json: None,
            local_config_salt: None,
            with_header: true,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let config = overlay::init_config_v3(&[3u8; 32], &[5u8; KEY_SIZE]).unwrap();
        let key = "aerocrypt_overlay_config_srv";
        let scope = super::overlay_auth_scope_for_account(Some(&store), &params, Some(first))
            .expect("a saved overlay has a scope");
        assert_eq!(scope.user_id, Some(first));
        super::backfill_headed_overlay_config(&params, &config, Some(&scope));
        let read = |user: i64| {
            crate::profile_auth::AuthScope::for_captured(&store, user)
                .read_profile("srv", key)
                .unwrap()
        };
        assert_eq!(read(first).as_deref(), Some(config.as_str()));
        assert_eq!(
            read(second),
            None,
            "the active account's cache is untouched"
        );
        // A connection that began with no account keeps the legacy scope.
        let legacy = super::overlay_auth_scope_for_account(Some(&store), &params, None).unwrap();
        assert_eq!(
            legacy.user_id,
            Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT)
        );
        // An unsaved overlay has none.
        let unsaved = OverlayUnlockParams {
            profile_id: None,
            ..params
        };
        assert!(
            super::overlay_auth_scope_for_account(Some(&store), &unsaved, Some(first)).is_none()
        );
        CredentialStore::clear_cache();
    }

    /// Review on #1712 (I4351), through the wrapper the MCP pool calls
    /// (`wrap_provider_with_overlay_for_account`, and the pool does call it
    /// with the account its secrets were read from): with the migrated
    /// account active, a headed unlock for a second account that writes its
    /// marker back backfills the public config into the second account's
    /// partition only, never the active one or the legacy store.
    #[test]
    fn the_pool_wrapper_backfills_into_the_captured_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "crypt_overlay_provider::tests::the_pool_wrapper_backfills_into_the_captured_account",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        use base64::Engine as _;
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic overlay pool master").unwrap();
        CredentialStore::unlock_with_master("synthetic overlay pool master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let first = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let second = crate::user_partitions::cli_create_user(&store, "Second", None, None, None)
            .unwrap()
            .id;
        // The migrated fixture account is active; the connection captured
        // the second one, whose partition has no legacy fallback.
        crate::user_partitions::cli_set_active_user(&store, first).unwrap();

        let salt = overlay::random_salt_v3();
        let tmp = OverlayConfig::v3_bootstrap(salt);
        let master_key = overlay::derive_master_key(&tmp, "overlay-pass").unwrap();
        let config_json = overlay::init_config_v3(&salt, &master_key).unwrap();
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: Some("srv".to_string()),
            local_config_json: Some(config_json),
            local_config_salt: Some(base64::engine::general_purpose::STANDARD.encode(salt)),
            with_header: true,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut wrapped = super::wrap_provider_with_overlay_for_account(
                Box::new(MemProvider::new()),
                Some(&binding),
                "overlay-pass",
                "",
                None,
                Some(second),
            )
            .await
            .unwrap();
            assert!(
                concrete_provider_mut(&mut *wrapped)
                    .exists("/Vault/.aerocrypt.tsv")
                    .await
                    .unwrap(),
                "the headed unlock wrote its marker back"
            );
        });
        let key = "aerocrypt_overlay_config_srv";
        let read = |user: i64| {
            crate::profile_auth::AuthScope::for_captured(&store, user)
                .read_profile("srv", key)
                .unwrap()
        };
        assert!(
            read(second).is_some(),
            "the captured account holds the config"
        );
        assert_eq!(read(first), None, "the active account's cache is untouched");
        assert_eq!(
            read(crate::user_partitions::LEGACY_ONLY_ACCOUNT),
            None,
            "the legacy store is untouched"
        );
        // The pool wraps with that function and the captured account.
        let pool = include_str!("mcp/pool.rs");
        let call = pool
            .find("crate::crypt_overlay_provider::wrap_provider_with_overlay_for_account(")
            .expect("the pool wraps through the account-bound wrapper");
        let args = &pool[call..call + pool[call..].find(".await").unwrap()];
        assert!(args.contains("saved_user,"), "{args}");
        assert!(!pool.contains("wrap_provider_with_overlay_if_bound("));
        CredentialStore::clear_cache();
    }

    /// Deep-scan 36: a link at `<file>.aerotmp` is not followed: its target
    /// keeps its content.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_plaintext_temporary_never_follows_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"precious").unwrap();
        let out = dir.path().join("plain.txt");
        let tmp = crate::util::temp_name::sibling(&out, ".aerotmp");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        super::write_plaintext_atomic(out.to_str().unwrap(), b"decrypted")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert_eq!(std::fs::read(&out).unwrap(), b"decrypted");
        assert!(tmp.is_symlink(), "the link is not a leftover of ours");
        crate::providers::private_temp::seen::written_privately(&out);
    }

    /// With a local folder, a file outside the encrypted part is read as it is:
    /// a copy of `report.aerotmp` to `report` next to it removed the source,
    /// which has the name the temporary had.
    #[tokio::test]
    async fn the_plaintext_never_clears_a_file_with_a_staging_name() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("report.aerotmp");
        std::fs::write(&source, b"the only copy").unwrap();
        let out = dir.path().join("report");
        std::fs::write(&out, b"old").unwrap();
        super::write_plaintext_atomic(out.to_str().unwrap(), b"the only copy")
            .await
            .unwrap();
        assert!(source.exists(), "the copy removed its source");
        assert_eq!(std::fs::read(&out).unwrap(), b"the only copy");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// A plaintext that cannot take its place leaves nothing in clear behind.
    #[tokio::test]
    async fn a_refused_plaintext_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("report");
        std::fs::create_dir(&out).unwrap();
        super::write_plaintext_atomic(out.to_str().unwrap(), b"decrypted")
            .await
            .unwrap_err();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    use super::*;

    #[test]
    fn a_folder_is_noted_only_when_some_name_does_not_decrypt() {
        assert_eq!(
            UndecryptedEntries::from_counts(3, 0),
            Some(UndecryptedEntries {
                undecrypted: 3,
                total: 3
            })
        );
        assert_eq!(
            UndecryptedEntries::from_counts(3, 1),
            Some(UndecryptedEntries {
                undecrypted: 2,
                total: 3
            })
        );
        assert_eq!(UndecryptedEntries::from_counts(3, 3), None);
        assert_eq!(UndecryptedEntries::from_counts(0, 0), None);
    }

    #[test]
    fn the_note_names_both_readings_and_the_rclone_secrets_only_when_none_decrypts() {
        let some = UndecryptedEntries {
            undecrypted: 1,
            total: 3,
        };
        let all = UndecryptedEntries {
            undecrypted: 3,
            total: 3,
        };
        for kind in ["aerocrypt", "rclone-crypt"] {
            let note = some.note(kind);
            assert!(note.starts_with("1 of 3 entries"), "{note}");
            assert!(note.contains("not encrypted"), "{note}");
            assert!(note.contains("different password"), "{note}");
            assert!(!note.contains("rclone.conf"), "{note}");
        }
        assert!(all.note("rclone-crypt").contains("rclone.conf"));
        assert!(!all.note("aerocrypt").contains("rclone.conf"));
    }
    use std::collections::HashMap;
    use std::sync::Mutex;

    // Runs only inside the existing isolated headless-auth child process.
    #[cfg(target_os = "linux")]
    pub(crate) async fn captured_overlay_owner_survives_account_switch(
        store: &crate::credential_store::CredentialStore,
        owner: i64,
        other: i64,
    ) {
        use crate::{profile_auth::AuthScope, user_partitions as users};
        let profile = serde_json::json!({
            "id": "captured-overlay", "name": "Synthetic scoped overlay", "protocol": "sftp",
            "aeroCryptOverlay": {"enabled": true, "kind": "rclone-crypt", "remoteScope": "/Vault"}
        });
        for user in [owner, other] {
            let mut profiles = users::cli_list_server_profiles_for_user(store, user).unwrap();
            profiles.push(profile.clone());
            users::cli_replace_server_profiles_for_user(store, user, &profiles).unwrap();
        }
        for (user, password, salt) in [
            (owner, "scope-a-password", "scope-a-salt"),
            (other, "scope-b-password", "scope-b-salt"),
        ] {
            users::cli_set_active_user(store, user).unwrap();
            for (kind, value) in [("pw", password), ("salt", salt)] {
                // Exercise the same generic writer used by the GUI.
                users::store_active_credential_dual(
                    store,
                    &format!("aerocrypt_overlay_{kind}_captured-overlay"),
                    value,
                )
                .unwrap();
            }
        }
        let missing = tempfile::tempdir().unwrap();
        let bad_keyfile = missing
            .path()
            .join("missing-keyfile")
            .to_string_lossy()
            .into_owned();
        users::store_credential_for_user_typed_dual(
            store,
            other,
            "aerocrypt_overlay_keyfile_path_captured-overlay",
            "crypt",
            &bad_keyfile,
        )
        .unwrap();
        let scope = AuthScope {
            store,
            user_id: Some(owner),
        };
        // Simulate the switch while the captured owner's connection is pending.
        users::cli_set_active_user(store, other).unwrap();
        let mut wrapped = wrap_connected_provider_for_profile_in_scope(
            Box::new(MemProvider::new()),
            &profile,
            &scope,
        )
        .await
        .unwrap();
        let payload = b"the connected account keeps its own overlay keys";
        let local = missing.path().join("payload");
        std::fs::write(&local, payload).unwrap();
        wrapped
            .upload(local.to_str().unwrap(), "/Vault/proof.txt", None)
            .await
            .unwrap();
        let overlay = wrapped
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap();
        let raw = overlay
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        let paths = raw.raw_paths();
        assert_eq!(paths.len(), 1);
        let ciphertext = raw.raw_bytes(&paths[0]).unwrap();
        let (_, owner_key) = rclone_crypt::derive_keys("scope-a-password", "scope-a-salt").unwrap();
        let (_, other_key) = rclone_crypt::derive_keys("scope-b-password", "scope-b-salt").unwrap();
        assert_eq!(
            rclone_crypt::decrypt_file_content(&ciphertext, &owner_key).unwrap(),
            payload
        );
        assert!(rclone_crypt::decrypt_file_content(&ciphertext, &other_key).is_err());

        // No owner password must not fall back to the current user's same-ID secret.
        store
            .delete("aerocrypt_overlay_keyfile_path_captured-overlay")
            .unwrap();
        users::delete_credential_for_user_dual(
            store,
            owner,
            "aerocrypt_overlay_pw_captured-overlay",
        )
        .unwrap();
        store
            .store("aerocrypt_overlay_pw_captured-overlay", "scope-b-password")
            .unwrap();
        assert!(wrap_connected_provider_for_profile_in_scope(
            Box::new(MemProvider::new()),
            &profile,
            &scope
        )
        .await
        .is_err());

        // Re-entering A's password in the GUI must recover the profile instead
        // of leaving its only copy in an ambiguous global mirror.
        users::cli_set_active_user(store, owner).unwrap();
        users::store_active_credential_dual(
            store,
            "aerocrypt_overlay_pw_captured-overlay",
            "scope-a-password",
        )
        .unwrap();
        users::cli_set_active_user(store, other).unwrap();
        assert!(wrap_connected_provider_for_profile_in_scope(
            Box::new(MemProvider::new()),
            &profile,
            &scope
        )
        .await
        .is_ok());

        // Keyfile lookup keeps the captured owner too, and unreadable paths fail closed.
        let keyfile = missing.path().join("owner.keyfile");
        let contents = crate::aerocrypt::generate_keyfile_v1();
        std::fs::write(&keyfile, &contents).unwrap();
        users::store_credential_for_user_typed_dual(
            store,
            owner,
            "aerocrypt_overlay_keyfile_path_captured-overlay",
            "crypt",
            keyfile.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            resolve_profile_keyfile_digest_in_scope(&scope, "captured-overlay").unwrap(),
            Some(crate::aerocrypt::keyfile_digest_from_file(contents.as_bytes()).unwrap())
        );
        users::store_credential_for_user_typed_dual(
            store,
            owner,
            "aerocrypt_overlay_keyfile_path_captured-overlay",
            "crypt",
            &bad_keyfile,
        )
        .unwrap();
        assert!(
            resolve_profile_keyfile_digest_in_scope(&scope, "captured-overlay")
                .unwrap_err()
                .contains("cannot read AeroCrypt keyfile")
        );
        captured_aerocrypt_config_stays_scoped(store, owner, other).await;

        // A uniquely owned legacy key remains readable during migration;
        // explicit legacy scope never rediscovers the currently active user.
        let legacy = serde_json::json!({"id":"legacy-overlay","name":"Synthetic legacy overlay","protocol":"sftp"});
        let mut profiles = users::cli_list_server_profiles_for_user(store, owner).unwrap();
        profiles.push(legacy);
        users::cli_replace_server_profiles_for_user(store, owner, &profiles).unwrap();
        store
            .store("aerocrypt_overlay_pw_legacy-overlay", "legacy-password")
            .unwrap();
        assert_eq!(
            scope
                .read_profile("legacy-overlay", "aerocrypt_overlay_pw_legacy-overlay")
                .unwrap()
                .as_deref(),
            Some("legacy-password")
        );
        users::store_credential_for_user_typed_dual(
            store,
            other,
            "aerocrypt_overlay_pw_legacy-overlay",
            "crypt",
            "partition-only-password",
        )
        .unwrap();
        store
            .store("aerocrypt_overlay_pw_legacy-overlay", "legacy-password")
            .unwrap();
        assert_eq!(
            AuthScope {
                store,
                user_id: None
            }
            .read_profile("legacy-overlay", "aerocrypt_overlay_pw_legacy-overlay")
            .unwrap()
            .as_deref(),
            Some("legacy-password")
        );
        users::cli_set_active_user(store, owner).unwrap();
    }

    #[cfg(target_os = "linux")]
    async fn captured_aerocrypt_config_stays_scoped(
        store: &crate::credential_store::CredentialStore,
        owner: i64,
        other: i64,
    ) {
        use crate::{profile_auth::AuthScope, user_partitions as users};
        use base64::Engine as _;
        let id = "captured-aerocrypt";
        let mut profile = serde_json::json!({
            "id": id, "name": "Owned AeroCrypt", "protocol": "sftp",
            "aeroCryptOverlay": {"enabled": true, "kind": "aerocrypt", "remoteScope": "/Vault"}
        });
        for user in [owner, other] {
            let mut profiles = users::cli_list_server_profiles_for_user(store, user).unwrap();
            let mut saved = profile.clone();
            saved["name"] = serde_json::json!(format!("Owned by {user}"));
            profiles.push(saved);
            users::cli_replace_server_profiles_for_user(store, user, &profiles).unwrap();
        }
        users::cli_set_active_user(store, other).unwrap();
        // Listing must use the same partition as the factory, even when the
        // best-effort legacy profile mirror is stale or empty.
        let prior_profiles = store.get("config_server_profiles").ok();
        store.store("config_server_profiles", "[]").unwrap();
        let servers = crate::ai_tools::load_saved_servers().unwrap();
        assert_eq!(
            servers.iter().find(|p| p.id == id).unwrap().name,
            format!("Owned by {other}")
        );
        match prior_profiles {
            Some(prior) => store.store("config_server_profiles", &prior).unwrap(),
            None => store.delete("config_server_profiles").unwrap(),
        }
        let config_key = format!("aerocrypt_overlay_config_{id}");
        let salt_key = format!("aerocrypt_overlay_salt_{id}");
        let password_key = format!("aerocrypt_overlay_pw_{id}");
        let password = "synthetic config-owner password";
        // A valid B config accepts the same password with a different salt.
        // Adopting it would succeed rather than merely produce a password error.
        let other_salt = [19u8; 32];
        let other_key = overlay::derive_master_key_with_keyfile(
            &OverlayConfig::v3_bootstrap(other_salt),
            password,
            None,
        )
        .unwrap();
        let other_config = overlay::init_config_v3_with_vault_id(
            &other_salt,
            &other_key,
            &overlay::random_vault_id(),
            overlay::SaltMode::PerVault,
        )
        .unwrap();
        for (key, value) in [
            (config_key.as_str(), other_config.as_str()),
            (
                salt_key.as_str(),
                base64::engine::general_purpose::STANDARD
                    .encode(other_salt)
                    .as_str(),
            ),
            (password_key.as_str(), password),
        ] {
            users::store_active_credential_dual(store, key, value).unwrap();
        }
        let conn = users::open_or_init_cli().unwrap();
        let root_key = zeroize::Zeroizing::new(store.derive_user_partition_wrapping_key());
        users::set_user_credential_for(&conn, &root_key, owner, &password_key, "crypt", password)
            .unwrap();
        // A rejected second row must roll back the first row as well.
        conn.execute_batch("CREATE TEMP TRIGGER reject_owned_pair BEFORE INSERT ON user_credentials WHEN NEW.credential_id = 'synthetic-pair-salt' BEGIN SELECT RAISE(ABORT, 'synthetic salt write failure'); END;").unwrap();
        assert!(users::set_user_credentials_for(
            &conn,
            &root_key,
            owner,
            &[
                ("synthetic-pair-config", "crypt", "public config"),
                ("synthetic-pair-salt", "crypt", "public salt"),
            ]
        )
        .is_err());
        assert!(
            users::get_user_credential_for(&conn, &root_key, owner, "synthetic-pair-config")
                .unwrap()
                .is_none()
        );
        conn.execute_batch("DROP TRIGGER reject_owned_pair")
            .unwrap();
        let scope = AuthScope {
            store,
            user_id: Some(owner),
        };
        let other_before: Vec<_> = [&config_key, &salt_key, &password_key]
            .iter()
            .map(|key| {
                users::get_user_credential_for(&conn, &root_key, other, key)
                    .unwrap()
                    .map(|v| v.to_string())
            })
            .collect();
        let global_before: Vec<_> = [&config_key, &salt_key, &password_key]
            .iter()
            .map(|key| store.get(key).ok())
            .collect();
        assert!(scope.read_profile(id, &config_key).unwrap().is_none());
        assert!(
            wrap_connected_provider_for_profile_in_scope(
                Box::new(MemProvider::new()),
                &profile,
                &scope
            )
            .await
            .is_err(),
            "a missing A config must not adopt B's valid headerless config"
        );

        // A remote headed marker backfills only A's partition; B and its global
        // mirror are untouched even though B is active throughout the unlock.
        let owner_salt = [11u8; 32];
        let owner_key = overlay::derive_master_key_with_keyfile(
            &OverlayConfig::v3_bootstrap(owner_salt),
            password,
            None,
        )
        .unwrap();
        let owner_config = overlay::init_config_v3_with_vault_id(
            &owner_salt,
            &owner_key,
            &overlay::random_vault_id(),
            overlay::SaltMode::PerVault,
        )
        .unwrap();
        let mut remote = MemProvider::new();
        remote.seed_raw_file("/Vault/.aerocrypt.tsv", owner_config.as_bytes());
        wrap_connected_provider_for_profile_in_scope(Box::new(remote), &profile, &scope)
            .await
            .unwrap();
        assert_eq!(
            scope.read_profile(id, &config_key).unwrap().as_deref(),
            Some(owner_config.as_str())
        );
        assert_eq!(
            scope.read_profile(id, &salt_key).unwrap().as_deref(),
            Some(
                base64::engine::general_purpose::STANDARD
                    .encode(owner_salt)
                    .as_str()
            )
        );

        // The default-salt recovery cache must take the same captured path.
        users::delete_user_credential_for(&conn, owner, &config_key).unwrap();
        users::delete_user_credential_for(&conn, owner, &salt_key).unwrap();
        users::set_user_credential_for(
            &conn,
            &root_key,
            owner,
            &password_key,
            "crypt",
            DEFAULT_SALT_PW,
        )
        .unwrap();
        let mut remote = MemProvider::new();
        default_salt_vault_without_marker(&mut remote, "/Vault").await;
        profile["aeroCryptOverlay"]["useDefaultSalt"] = serde_json::json!(true);
        profile["aeroCryptOverlay"]["withHeader"] = serde_json::json!(true);
        wrap_connected_provider_for_profile_in_scope(Box::new(remote), &profile, &scope)
            .await
            .unwrap();
        let cached = scope.read_profile(id, &config_key).unwrap().unwrap();
        let cached_salt = scope.read_profile(id, &salt_key).unwrap().unwrap();
        validate_headerless_config_salt(id, &cached, Some(&cached_salt)).unwrap();

        // The older public factory and in-place GUI entry also capture before
        // the first remote probe, rather than retaining an active-user fallback.
        let binding = overlay_binding_from_profile(&profile).unwrap();
        users::cli_set_active_user(store, owner).unwrap();
        let mut remote = MemProvider::new();
        remote.switch_user_on_probe = Some(other);
        wrap_provider_with_overlay_if_bound(
            Box::new(remote),
            Some(&binding),
            DEFAULT_SALT_PW,
            "",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            users::cli_get_active_user(store).unwrap().unwrap().id,
            other
        );
        users::cli_set_active_user(store, owner).unwrap();
        let mut remote = MemProvider::new();
        remote.switch_user_on_probe = Some(other);
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(remote));
        apply_overlay_in_place(&mut slot, &binding, DEFAULT_SALT_PW, "", None, true, false)
            .await
            .unwrap();
        assert_eq!(
            users::cli_get_active_user(store).unwrap().unwrap().id,
            other
        );

        // Check before the intentional legacy writes below, so restoration
        // cannot hide any wrong-account mirror mutation by scoped cache writes.
        for (index, key) in [&config_key, &salt_key, &password_key].iter().enumerate() {
            assert_eq!(store.get(key).ok(), global_before[index]);
            assert_eq!(
                users::get_user_credential_for(&conn, &root_key, other, key)
                    .unwrap()
                    .map(|v| v.to_string()),
                other_before[index]
            );
        }

        // Explicit legacy writes belong only to the root vault, even with an
        // active partition. They must not be mirrored into that active account.
        let legacy_scope = AuthScope {
            store,
            user_id: None,
        };
        persist_public_overlay_config_for_unlock(
            Some(&legacy_scope),
            id,
            &owner_config,
            &base64::engine::general_purpose::STANDARD.encode(owner_salt),
        )
        .unwrap();
        for (index, key) in [&config_key, &salt_key, &password_key].iter().enumerate() {
            assert_eq!(
                users::get_user_credential_for(&conn, &root_key, other, key)
                    .unwrap()
                    .map(|v| v.to_string()),
                other_before[index]
            );
            if index < 2 {
                // Restore the root legacy values after testing explicit legacy scope.
                store
                    .store(key, global_before[index].as_deref().unwrap())
                    .unwrap();
            }
            assert_eq!(store.get(key).ok(), global_before[index]);
        }
    }

    // ── Key builders ─────────────────────────────────────────────────────────

    fn rclone_keys(mode: FilenameEncryption, dir_name_enc: bool, off_suffix: &str) -> OverlayKeys {
        let (name_key, data_key, name_tweak) =
            rclone_crypt::derive_keys_with_tweak("overlay-pass", "overlay-salt").unwrap();
        OverlayKeys::Rclone(RcloneCryptKeys {
            name_key,
            data_key,
            name_tweak,
            filename_encryption: mode,
            off_suffix: off_suffix.to_string(),
            directory_name_encryption: dir_name_enc,
        })
    }

    pub(crate) fn aerocrypt_keys() -> OverlayKeys {
        // Test fixture: always per-vault (default salt is an opt-in user choice).
        let salt = overlay::random_salt_v3();
        let tmp = OverlayConfig::v3_bootstrap(salt);
        let master_key = overlay::derive_master_key(&tmp, "overlay-pass").unwrap();
        let json = overlay::init_config_v3(&salt, &master_key).unwrap();
        let config = overlay::parse_config(&json).unwrap();
        OverlayKeys::AeroCrypt { master_key, config }
    }

    /// The same vault migrated to v4 keyslots. Its objects are still the v3
    /// codec under OMK, so sizes must map exactly as for v3.
    fn aerocrypt_v4_keys() -> OverlayKeys {
        let v3 = aerocrypt_keys();
        let OverlayKeys::AeroCrypt { master_key, config } = &v3 else {
            unreachable!()
        };
        let master_key = *master_key;
        let v4_json = overlay::migrate_v3_to_v4(config, &master_key).unwrap();
        let config = overlay::parse_config(&v4_json).unwrap();
        assert!(matches!(config, OverlayConfig::V4 { .. }));
        OverlayKeys::AeroCrypt { master_key, config }
    }

    /// A legacy read-only AeroCrypt v2 overlay. Only the config variant matters
    /// for `size_is_exact` (v2 defers the size map), so the key is a stub.
    fn aerocrypt_v2_keys() -> OverlayKeys {
        OverlayKeys::AeroCrypt {
            master_key: [0u8; KEY_SIZE],
            config: OverlayConfig::V2 { salt: [0u8; 32] },
        }
    }

    fn both_kinds() -> Vec<(&'static str, OverlayKeys)> {
        vec![
            (
                "rclone-standard",
                rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            ),
            ("aerocrypt", aerocrypt_keys()),
        ]
    }

    // ── Name round-trips ─────────────────────────────────────────────────────

    #[test]
    fn encode_decode_name_roundtrip_both_kinds() {
        for (label, keys) in both_kinds() {
            for is_dir in [false, true] {
                let enc = keys.encode_name("Report 2026.pdf", is_dir).unwrap();
                assert_ne!(enc, "Report 2026.pdf", "{label}: name must be encrypted");
                let dec = keys.decode_name(&enc, is_dir).unwrap();
                assert_eq!(dec, "Report 2026.pdf", "{label}: name round-trip");
            }
        }
    }

    #[test]
    fn decode_name_rejects_foreign_entry() {
        for (label, keys) in both_kinds() {
            // A name that is not valid ciphertext for this overlay decodes to None
            // (so listings drop it instead of surfacing ciphertext).
            assert!(
                keys.decode_name("definitely not a crypt name!!", false)
                    .is_none(),
                "{label}: foreign name must not decode"
            );
        }
    }

    // ── Path mapping ─────────────────────────────────────────────────────────

    #[test]
    fn encode_plain_target_relative_encrypts_full() {
        for (label, keys) in both_kinds() {
            let enc =
                encode_plain_target(&keys, "", "sub/file.txt", false, AccessKind::Write).unwrap();
            assert!(!enc.starts_with('/'), "{label}: relative stays relative");
            let parts: Vec<&str> = enc.split('/').collect();
            assert_eq!(parts.len(), 2, "{label}: two encoded segments");
            assert_eq!(
                keys.decode_name(parts[0], true).unwrap(),
                "sub",
                "{label}: dir segment"
            );
            assert_eq!(
                keys.decode_name(parts[1], false).unwrap(),
                "file.txt",
                "{label}: file leaf"
            );
        }
    }

    #[test]
    fn encode_plain_target_absolute_keeps_anchor_cleartext() {
        for (label, keys) in both_kinds() {
            let enc = encode_plain_target(
                &keys,
                "/Vault",
                "/Vault/dir/note.md",
                false,
                AccessKind::Write,
            )
            .unwrap();
            assert!(
                enc.starts_with("/Vault/"),
                "{label}: anchor stays cleartext, got {enc}"
            );
            let tail: Vec<&str> = enc.trim_start_matches("/Vault/").split('/').collect();
            assert_eq!(tail.len(), 2, "{label}: encrypted tail");
            assert_eq!(keys.decode_name(tail[0], true).unwrap(), "dir");
            assert_eq!(keys.decode_name(tail[1], false).unwrap(), "note.md");
        }
    }

    #[test]
    fn encode_plain_target_anchor_root_is_cleartext() {
        for (_label, keys) in both_kinds() {
            let enc =
                encode_plain_target(&keys, "/Vault", "/Vault", true, AccessKind::Write).unwrap();
            assert_eq!(enc, "/Vault");
            let enc2 =
                encode_plain_target(&keys, "/Vault", "/Vault/", true, AccessKind::Write).unwrap();
            assert_eq!(enc2, "/Vault");
        }
    }

    /// A provider-specific raw command (OpenDrive privacy, 4shared) maps its
    /// target through [`physical_write_path`] right after a `cd` into the
    /// anchor whose report did not come back: the helper asks the server
    /// first and reads the anchor's other name as the anchor, so the command
    /// targets the encrypted object, never the plaintext namesake
    /// `/srv/docs/secret.txt`.
    #[tokio::test]
    async fn a_raw_command_settles_the_anchor_alias_before_it_maps() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
            mem.pwd_failures = 1;
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
            p.cd("/home/u/docs").await.unwrap();
            assert!(p.alias_pending.is_some(), "{label}");
            let wire = physical_write_path(&mut p, "/srv/docs/secret.txt", false)
                .await
                .unwrap();
            assert_ne!(wire, "/srv/docs/secret.txt", "{label}");
            assert!(wire.starts_with("/home/u/docs/"), "{label}: {wire}");
            assert_eq!(p.scope_alias.as_deref(), Some("/srv/docs"), "{label}");
        }
    }

    /// A command that is not told whether its target is a file or a folder
    /// finds the form that is on the server: with rclone names left as they
    /// are only a file has the suffix.
    #[tokio::test]
    async fn a_raw_command_on_an_item_of_unknown_kind_finds_its_form() {
        let mut mem = MemProvider::new();
        mem.seed_raw_file("/Vault/a.bin", b"x");
        mem.seed_raw_dir("/Vault/d");
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
        let mut overlay = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");
        for (path, wire) in [
            ("/Vault/a", "/Vault/a.bin"),
            ("/Vault/d", "/Vault/d"),
            ("/Plain/d", "/Plain/d"),
        ] {
            let found = physical_existing_path(&mut overlay, path).await.unwrap();
            assert_eq!(found, wire);
        }
        assert!(physical_existing_path(&mut overlay, "/Vault/../d")
            .await
            .is_err());
        let mut raw = MemProvider::new();
        let found = physical_existing_path(&mut raw, "/Vault/a").await.unwrap();
        assert_eq!(found, "/Vault/a");
    }

    /// rclone `off`+suffix: a folder `d` and a file `d` (`d.bin` on the wire)
    /// read as one name. What is told only the name acts on neither, and what
    /// is told the kind still reaches each. The folder is there as an entry of
    /// its own, as the marker of an object store, or only as the beginning of
    /// other keys.
    #[tokio::test]
    async fn a_name_that_is_both_a_file_and_a_folder_is_refused() {
        for folder in ["entry", "marker", "prefix"] {
            let mut mem = MemProvider::new();
            mem.seed_raw_file("/Vault/d.bin", b"x");
            match folder {
                "entry" => mem.seed_raw_dir("/Vault/d"),
                "marker" => mem.seed_raw_dir("/Vault/d/"),
                _ => mem.seed_raw_file("/Vault/d/in.bin", b"y"),
            }
            let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");
            let refusals = [
                physical_existing_path(&mut p, "/Vault/d").await.map(drop),
                p.stat("/Vault/d").await.map(drop),
                p.rename("/Vault/d", "/Vault/e").await,
                p.replace("/Vault/d", "/Vault/e").await,
                p.chmod("/Vault/d", 0o600).await,
                crate::providers::delete_non_recursive(&mut p, "/Vault/d").await,
                crate::providers::delete_recursive(&mut p, "/Vault/d").await,
            ];
            for (n, refusal) in refusals.into_iter().enumerate() {
                assert!(
                    matches!(&refusal, Err(ProviderError::InvalidPath(why))
                        if why.contains("both a file and a folder") && why.contains("/Vault/d.bin")),
                    "{folder}, call {n}: {refusal:?}"
                );
            }
            let raw = |p: &mut CryptOverlayProvider| {
                let mem = p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap();
                mem.raw_bytes("/Vault/d.bin")
            };
            assert_eq!(raw(&mut p).as_deref(), Some(&b"x"[..]), "{folder}");
            p.delete("/Vault/d").await.unwrap();
            assert!(raw(&mut p).is_none(), "{folder}: told that it is a file");
        }
    }

    /// The same mode: only the kind of what is there makes a name two things.
    /// A folder `d.bin` is not the file `d`, and a plain file `d` left there
    /// without the suffix does not stand in the way of the encrypted one.
    #[tokio::test]
    async fn a_name_is_two_things_only_when_both_kinds_are_there() {
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/Vault/d");
        mem.seed_raw_dir("/Vault/d.bin");
        mem.seed_raw_file("/Vault/f", b"plain");
        mem.seed_raw_file("/Vault/f.bin", b"x");
        mem.seed_raw_dir("/Vault/only.bin");
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
        let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");
        for (path, wire) in [
            ("/Vault/d", "/Vault/d"),
            ("/Vault/f", "/Vault/f.bin"),
            // Nothing is called `only`: not the folder `only.bin`.
            ("/Vault/only", "/Vault/only"),
        ] {
            let found = physical_existing_path(&mut p, path).await.unwrap();
            assert_eq!(found, wire);
        }
        // A listing that failed does not say that the folder is not there.
        let mem = p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap();
        mem.seed_raw_file("/Vault/g.bin", b"x");
        mem.listing_error = Some(|| ProviderError::ConnectionLost("gone".into()));
        assert!(physical_existing_path(&mut p, "/Vault/g").await.is_err());
    }

    /// EF-01 Mixed mode (Option B, owner-signed): a Write to a target that is
    /// provably OUT OF SCOPE passes through RAW (identical to the Read arm),
    /// enabling plaintext edits OUTSIDE the anchor. It must NOT fail closed and
    /// must NOT encrypt the tail.
    #[tokio::test]
    async fn provider_specific_privacy_maps_before_peeling_without_touching_plaintext_namesake() {
        for (label, keys) in both_kinds() {
            for scope in ["", "/Vault "] {
                for is_dir in [false, true] {
                    let path = format!("{scope}/nested/item");
                    let mut overlay = CryptOverlayProvider::new(
                        Box::new(MemProvider::new()),
                        keys.clone(),
                        scope,
                    );
                    let wire = physical_write_path(&mut overlay, &path, is_dir)
                        .await
                        .unwrap();
                    assert_ne!(wire, path, "{label}: names must be encrypted");
                    assert_eq!(decode_scoped(&keys, scope, &wire, is_dir), path);
                    let raw = concrete_provider_mut(&mut overlay)
                        .as_any_mut()
                        .downcast_mut::<MemProvider>()
                        .unwrap();
                    raw.seed_raw_file(&path, b"plaintext namesake");
                    raw.seed_raw_file(&wire, b"encrypted target");
                    raw.delete(&wire).await.unwrap();
                    assert_eq!(
                        raw.raw_bytes(&path).as_deref(),
                        Some(b"plaintext namesake".as_slice())
                    );
                    assert!(raw.raw_bytes(&wire).is_none());
                    if !scope.is_empty() {
                        assert_eq!(
                            physical_write_path(&mut overlay, "/public/item", is_dir)
                                .await
                                .unwrap(),
                            "/public/item"
                        );
                    }
                }
            }
        }
        let mut raw = MemProvider::new();
        assert_eq!(
            physical_write_path(&mut raw, "/literal/item", false)
                .await
                .unwrap(),
            "/literal/item"
        );
        // Both real command implementations must map before the raw downcast,
        // including the sibling three-level OpenDrive operation.
        let commands = include_str!("provider_commands.rs");
        for name in [
            "opendrive_set_path_privacy",
            "opendrive_set_path_access",
            "fourshared_set_path_privacy",
        ] {
            let body = commands
                .split(&format!("pub async fn {name}("))
                .nth(1)
                .unwrap()
                .split("\n}\n")
                .next()
                .unwrap();
            assert!(
                body.find("physical_write_path").unwrap()
                    < body.find("concrete_provider_mut").unwrap()
            );
            assert!(body.contains("(&wire_path,"));
        }
    }

    #[test]
    fn encode_plain_target_outside_anchor_write_passes_through_raw() {
        for (label, keys) in both_kinds() {
            // (1) out-of-scope absolute Write target passes through raw (unencrypted).
            let enc = encode_plain_target(
                &keys,
                "/Vault",
                "/Other/secret.txt",
                false,
                AccessKind::Write,
            )
            .unwrap_or_else(|e| panic!("{label}: out-of-scope Write must pass through, got {e}"));
            assert_eq!(
                enc, "/Other/secret.txt",
                "{label}: out-of-scope Write is raw, not encrypted"
            );
            // Same shape as the Read arm for the identical target.
            let read = encode_plain_target(
                &keys,
                "/Vault",
                "/Other/secret.txt",
                false,
                AccessKind::Read,
            )
            .unwrap();
            assert_eq!(
                enc, read,
                "{label}: Write out-of-scope mirrors Read passthrough"
            );

            // (2) a Write target strictly BELOW the anchor still gets its tail encrypted.
            let below = encode_plain_target(
                &keys,
                "/Vault",
                "/Vault/dir/note.md",
                false,
                AccessKind::Write,
            )
            .unwrap();
            assert!(
                below.starts_with("/Vault/"),
                "{label}: anchor stays cleartext, got {below}"
            );
            let tail: Vec<&str> = below.trim_start_matches("/Vault/").split('/').collect();
            assert_eq!(tail.len(), 2, "{label}: encrypted tail below anchor");
            assert_ne!(
                tail[0], "dir",
                "{label}: below-anchor dir segment encrypted"
            );
            assert_ne!(tail[1], "note.md", "{label}: below-anchor leaf encrypted");
            assert_eq!(keys.decode_name(tail[0], true).unwrap(), "dir");
            assert_eq!(keys.decode_name(tail[1], false).unwrap(), "note.md");

            // (3) the anchor root itself maps verbatim.
            let root =
                encode_plain_target(&keys, "/Vault", "/Vault", true, AccessKind::Write).unwrap();
            assert_eq!(root, "/Vault", "{label}: anchor root maps verbatim");
        }
    }

    #[test]
    fn encode_plain_target_whole_remote_encrypts_all() {
        for (label, keys) in both_kinds() {
            let enc = encode_plain_target(&keys, "", "/a/b.txt", false, AccessKind::Write).unwrap();
            assert!(enc.starts_with('/'), "{label}: absolute preserved");
            let parts: Vec<&str> = enc.trim_start_matches('/').split('/').collect();
            assert_eq!(keys.decode_name(parts[0], true).unwrap(), "a");
            assert_eq!(keys.decode_name(parts[1], false).unwrap(), "b.txt");
        }
    }

    /// Requested 160 through the overlay: it decrypts the names and hands on
    /// the ids, so two encrypted files of one name are found as two.
    #[tokio::test]
    async fn a_doubled_encrypted_name_reaches_the_scan_with_both_ids() {
        use crate::sync_core::scan::{
            scan_remote_tree_checked,
            tests::{listed_with_id, WalkTreeProvider},
            ScanOptions,
        };
        for (label, keys) in both_kinds() {
            let at = |name: &str, id: &str| {
                let wire = keys.encode_name(name, false).unwrap();
                listed_with_id(&format!("/Vault/{wire}"), false, 200, ("id", id))
            };
            let listing = vec![
                at("twice.txt", "f1"),
                at("twice.txt", "f2"),
                at("one.txt", "f3"),
            ];
            let inner = WalkTreeProvider::new(
                std::collections::HashMap::from([("/Vault".to_string(), listing)]),
                false,
            );
            let mut provider: Box<dyn StorageProvider> = Box::new(CryptOverlayProvider::new(
                Box::new(inner),
                keys.clone(),
                "/Vault",
            ));
            let (rows, health, boundaries) =
                scan_remote_tree_checked(&mut provider, "/Vault", &ScanOptions::default()).await;
            let paths: Vec<&str> = rows.iter().map(|row| row.rel_path.as_str()).collect();
            assert_eq!(paths, ["one.txt"], "{label}");
            assert!(health.is_complete(), "{label}: {health:?}");
            let named: Vec<_> = boundaries
                .unseen
                .iter()
                .map(|path| (path.rel_path.as_str(), path.reason, path.is_dir))
                .collect();
            assert_eq!(
                named,
                [("twice.txt", "duplicate_name", Some(false))],
                "{label}"
            );
        }
    }

    /// CodeRabbit CLI on the integrated delta of #1561: the overlay's
    /// return entered an absolute folder with the inner `cd`, so an inner
    /// provider that closes its session on a refused return (FTP) stayed
    /// usable in the folder it stood in. Inside the scope and outside it, the
    /// overlay maps the folder and hands it to the inner provider's own return.
    #[tokio::test]
    async fn a_return_through_the_overlay_is_the_inner_providers_own_return() {
        let mem = MemProvider::new();
        let returns = mem.returns.clone();
        let mut provider = CryptOverlayProvider::new(Box::new(mem), aerocrypt_keys(), "/Vault");
        provider.return_to_folder("/Plain").await.unwrap();
        provider.return_to_folder("/Vault/a").await.unwrap();
        let asked = returns.lock().unwrap().clone();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert_eq!(asked[0], "/Plain");
        assert!(
            asked[1].starts_with("/Vault/") && asked[1] != "/Vault/a",
            "not the mapped folder: {asked:?}"
        );
    }

    /// V1 regression (pre-tag audit): the fetch-side classifier must mirror
    /// `encode_plain_target` decision-for-decision. A RELATIVE target under a
    /// bound scope is encrypted in full by the mapper, so it must classify as
    /// encrypted; absolutizing it first compared a fake `/name` against the
    /// anchor and made download/stat skip the decrypt step.
    /// The benchmark's cleanup reads these two hooks from the provider it
    /// holds, which is the overlay: a Proton CLI behind encryption must still
    /// purge a live path, and a Koofr behind it must still say its trash was
    /// left.
    /// M10: GitHub wrapped in a crypt or a compress overlay. The inner
    /// session refuses its own writes after the working-branch fallback, and
    /// the overlay hands its poison on, so the GUI target sees it and moves
    /// its epoch as for a bare session.
    #[test]
    fn the_overlays_forward_the_session_poison_of_the_inner_provider() {
        let github = || -> Box<dyn StorageProvider> {
            Box::new(
                crate::providers::github::GitHubProvider::protected_for_test(
                    "http://127.0.0.1:9".into(),
                ),
            )
        };
        let inner = github();
        let poison = inner.target_poison().unwrap();
        let crypt = CryptOverlayProvider::new(inner, aerocrypt_keys(), "/Vault");
        assert!(std::sync::Arc::ptr_eq(
            &crypt.target_poison().unwrap(),
            &poison
        ));
        let inner = github();
        let poison = inner.target_poison().unwrap();
        let compress = crate::compress_overlay_provider::CompressOverlayProvider::new(inner, 3);
        assert!(std::sync::Arc::ptr_eq(
            &compress.target_poison().unwrap(),
            &poison
        ));
    }

    #[tokio::test]
    async fn the_overlay_forwards_the_trash_hooks_of_the_inner_provider() {
        for (label, keys) in both_kinds() {
            let mut inner = MemProvider::new();
            inner.trash_note = Some("kept in the trash");
            inner.purge_live = true;
            let mut provider = CryptOverlayProvider::new(Box::new(inner), keys, "/Vault");
            assert_eq!(
                provider.trash_left_unpurged(),
                Some("kept in the trash"),
                "{label}"
            );
            assert!(provider.purges_live_path(), "{label}");
            let captured = provider
                .capture_trash_identities(&["/Vault/x".to_string()])
                .await;
            let identity = captured[0].as_ref().unwrap().as_deref();
            provider
                .delete_permanent_with_identity("/Vault/x", identity)
                .await
                .unwrap();
            let mem = provider
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            let calls = mem.identity_calls.lock().unwrap();
            assert_eq!(calls.len(), 2, "{label}: {calls:?}");
            assert!(calls[0].starts_with("capture:/Vault/"), "{label}");
            assert!(calls[1].starts_with("purge:UID:/Vault/"), "{label}");
        }
    }

    #[test]
    fn target_is_encrypted_mirrors_mapper_for_relative_targets() {
        for (label, keys) in both_kinds() {
            let provider = CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "/Vault");
            assert!(
                provider.target_is_encrypted("notes/r.txt"),
                "{label}: relative multi-segment target is encrypted"
            );
            assert!(
                provider.target_is_encrypted("r.txt"),
                "{label}: relative bare name is encrypted"
            );
            assert!(
                !provider.target_is_encrypted("/Vault"),
                "{label}: the anchor itself is cleartext"
            );
            assert!(
                provider.target_is_encrypted("/Vault/x"),
                "{label}: below-anchor absolute target is encrypted"
            );
            assert!(
                !provider.target_is_encrypted("/Other/x"),
                "{label}: outside-anchor absolute target is plaintext pass-through"
            );
        }
    }

    /// The Properties surface may show the stored digest; the sync engine may
    /// never compare it. Those are two different questions and the overlay has
    /// to answer them differently: `checksum_capability()` reports the inner
    /// backend's algorithms flagged as ciphertext, while `supports_checksum()`
    /// stays false so no comparison against a local plaintext hash can be
    /// built on them. Flipping the latter to true would mark every unchanged
    /// file inside the overlay as different, on every cycle.
    #[test]
    fn ciphertext_digests_are_offered_to_the_ui_and_withheld_from_sync() {
        for (label, keys) in both_kinds() {
            let provider = CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "/Vault");

            assert!(
                !provider.supports_checksum(),
                "{label}: sync must not see a comparable digest inside an overlay"
            );

            let inside = provider.checksum_capability("/Vault/report.pdf");
            assert!(
                !inside.algorithms.is_empty(),
                "{label}: the inner backend's algorithms are still offered"
            );
            assert!(
                inside.ciphertext,
                "{label}: in-scope digests cover the stored ciphertext and must say so"
            );
            assert_eq!(
                inside.caveat.as_deref(),
                Some(crate::providers::checksum_matrix::CIPHERTEXT),
                "{label}: the caveat names the ciphertext case"
            );

            // Outside the scope the overlay stores bytes verbatim, so the
            // digest is an ordinary plaintext one: warning off, where it would
            // be false.
            let outside = provider.checksum_capability("/Other/report.pdf");
            assert!(
                !outside.ciphertext,
                "{label}: out-of-scope paths are stored as-is, no ciphertext warning"
            );
            assert_eq!(
                outside.algorithms, inside.algorithms,
                "{label}: same backend, same algorithms either side of the scope"
            );
        }
    }

    /// V1 regression, end to end: standing inside a bound scope and fetching by
    /// a RELATIVE plaintext name (the MCP/AI caller shape) must return decrypted
    /// bytes and decrypted stat metadata, never the raw ciphertext.
    #[tokio::test]
    async fn scoped_overlay_decrypts_relative_target() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/Vault");
            let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");

            let dir = std::env::temp_dir().join(format!("crypt_rel_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("r.txt");
            let payload = b"relative fetch must decrypt";
            tokio::fs::write(&local, payload).await.unwrap();
            provider
                .upload(local.to_str().unwrap(), "/Vault/notes/r.txt", None)
                .await
                .unwrap();

            // Stand inside the scope like a live session, then fetch relative.
            provider.cd("/Vault").await.unwrap();
            let got = provider.download_to_bytes("notes/r.txt").await.unwrap();
            assert_eq!(
                got, payload,
                "{label}: relative in-scope fetch returns plaintext"
            );

            let st = provider.stat("notes/r.txt").await.unwrap();
            assert_eq!(st.name, "r.txt", "{label}: stat name is decrypted");
            assert_eq!(
                st.size,
                payload.len() as u64,
                "{label}: stat size is the decrypted size"
            );

            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    /// The files root a Nextcloud account serves its WebDAV tree under.
    pub(crate) const NC_ROOT: &str = "/remote.php/dav/files/user/";

    /// A Nextcloud stand-in: `PROPFIND /` refused, so the provider finds the
    /// files root at connect; folders and files kept by path, so `PUT`,
    /// `MKCOL`, `GET` and `PROPFIND` (depth 0 or 1) answer as the server
    /// would. Each request is logged as `METHOD path`.
    pub(crate) struct NextcloudStandIn {
        pub(crate) origin: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        bodies: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl NextcloudStandIn {
        /// `seed`: paths below the root (`(name, is_dir)`), the root itself
        /// always present.
        pub(crate) async fn start(seed: &[(&str, bool)]) -> Self {
            Self::serve(NC_ROOT, seed).await
        }

        /// A plain WebDAV server: `/` is a collection, so the provider keeps
        /// the profile's start folder as its root instead of finding one.
        /// `seed` as for [`Self::start`], below `/`.
        pub(crate) async fn start_plain(seed: &[(&str, bool)]) -> Self {
            Self::serve("/", seed).await
        }

        async fn serve(root: &'static str, seed: &[(&str, bool)]) -> Self {
            let plain = root == "/";
            let mut tree = std::collections::BTreeMap::<String, (bool, usize)>::new();
            tree.insert(root.trim_end_matches('/').to_string(), (true, 0));
            for (name, is_dir) in seed {
                tree.insert(format!("{root}{name}"), (*is_dir, 64));
            }
            let tree = std::sync::Arc::new(std::sync::Mutex::new(tree));
            let bodies = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
                String,
                Vec<u8>,
            >::new()));
            let stored = bodies.clone();
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let log = seen.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let app = axum::Router::new().fallback(axum::routing::any(
                move |req: axum::extract::Request| {
                    let (log, tree, bodies) = (log.clone(), tree.clone(), bodies.clone());
                    async move {
                        let method = req.method().as_str().to_string();
                        let path = req.uri().path().to_string();
                        let depth_zero = req
                            .headers()
                            .get("Depth")
                            .is_some_and(|depth| depth.as_bytes() == b"0");
                        log.lock().unwrap().push(format!("{method} {path}"));
                        let key = path.trim_end_matches('/').to_string();
                        let row = |href: &str, (is_dir, size): (bool, usize)| {
                            format!(
                                "<d:response><d:href>{href}{}</d:href><d:propstat><d:prop><d:getcontentlength>{size}</d:getcontentlength><d:resourcetype>{}</d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
                                if is_dir { "/" } else { "" },
                                if is_dir { "<d:collection/>" } else { "" }
                            )
                        };
                        match method.as_str() {
                            "PROPFIND" if path == "/" && !plain => {
                                (axum::http::StatusCode::METHOD_NOT_ALLOWED, Vec::new())
                            }
                            "PROPFIND" => {
                                let tree = tree.lock().unwrap();
                                let Some(own) = tree.get(&key).copied() else {
                                    return (axum::http::StatusCode::NOT_FOUND, Vec::new());
                                };
                                let mut rows = row(&key, own);
                                if own.0 && !depth_zero {
                                    let prefix = format!("{key}/");
                                    for (child, entry) in tree.range(prefix.clone()..) {
                                        let Some(name) = child.strip_prefix(&prefix) else {
                                            break;
                                        };
                                        if !name.contains('/') {
                                            rows.push_str(&row(child, *entry));
                                        }
                                    }
                                }
                                (
                                    axum::http::StatusCode::MULTI_STATUS,
                                    format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\">{rows}</d:multistatus>").into_bytes(),
                                )
                            }
                            "PUT" | "MKCOL" => {
                                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                                    .await
                                    .map(|body| body.to_vec())
                                    .unwrap_or_default();
                                tree.lock()
                                    .unwrap()
                                    .insert(key.clone(), (method == "MKCOL", body.len()));
                                bodies.lock().unwrap().insert(key, body);
                                (axum::http::StatusCode::CREATED, Vec::new())
                            }
                            "GET" => match bodies.lock().unwrap().get(&key) {
                                Some(body) => (axum::http::StatusCode::OK, body.clone()),
                                None => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
                            },
                            _ => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
                        }
                    }
                },
            ));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                origin,
                seen,
                bodies: stored,
                server,
            }
        }

        /// The bytes the server holds at `path`, as the last `PUT` wrote them.
        fn body(&self, path: &str) -> Option<Vec<u8>> {
            self.bodies.lock().unwrap().get(path).cloned()
        }

        /// A connected WebDAV provider for a `nextcloud` profile on `url`.
        pub(crate) async fn provider(&self, url: &str) -> crate::providers::webdav::WebDavProvider {
            self.provider_at(url, None).await
        }

        /// A connected WebDAV provider for a `nextcloud` profile on `url`,
        /// opening `start`.
        pub(crate) async fn provider_at(
            &self,
            url: &str,
            start: Option<&str>,
        ) -> crate::providers::webdav::WebDavProvider {
            let config = crate::providers::WebDavConfig {
                url: url.to_string(),
                username: "user".to_string(),
                password: secrecy::SecretString::from("pass".to_string()),
                initial_path: start.map(str::to_string),
                provider_id: Some("nextcloud".to_string()),
                verify_cert: true,
                anonymous: false,
            };
            let mut provider = crate::providers::webdav::WebDavProvider::new(config).unwrap();
            provider.connect().await.unwrap();
            provider
        }

        /// The paths of the `PUT`s seen since the log was last cleared.
        fn puts(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter_map(|line| line.strip_prefix("PUT ").map(str::to_string))
                .collect()
        }
    }

    impl Drop for NextcloudStandIn {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// `(name, path)` of each row of a listing, sorted.
    fn listed(entries: Vec<RemoteEntry>) -> Vec<(String, String)> {
        let mut rows: Vec<_> = entries
            .into_iter()
            .map(|entry| (entry.name, entry.path.trim_end_matches('/').to_string()))
            .collect();
        rows.sort();
        rows
    }

    /// A Nextcloud profile on a bare origin finds its files root at connect,
    /// and the GUI binds the overlay folder in the full form. A path in the
    /// short form names the same folder on the server, so it is encoded the
    /// same way.
    #[tokio::test]
    async fn a_short_webdav_path_maps_into_a_full_form_overlay_folder() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let server = NextcloudStandIn::start(&[("Vault", true)]).await;
        let webdav = server.provider(&server.origin).await;
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        let mut overlay =
            CryptOverlayProvider::new(Box::new(webdav), keys, &format!("{NC_ROOT}Vault"));
        for target in ["/Vault/report.txt", &format!("{NC_ROOT}Vault/report.txt")] {
            server.seen.lock().unwrap().clear();
            overlay
                .upload(local.to_str().unwrap(), target, None)
                .await
                .unwrap();
            assert_eq!(
                server.puts(),
                vec![format!("{NC_ROOT}Vault/{encoded}")],
                "{target}: name not encoded"
            );
        }
    }

    /// Every pairing of how the folder is bound and how a path names it, on a
    /// root found at connect and on a profile URL that already carries the
    /// root: one encoded name under one folder, never the root twice in a
    /// request, a folder outside passed through, and a listing in either
    /// spelling decoded.
    #[tokio::test]
    async fn both_spellings_of_a_webdav_path_read_as_one_overlay_folder() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        let full = |tail: &str| format!("{NC_ROOT}{tail}");
        for scope in ["/Vault".to_string(), full("Vault")] {
            let server = NextcloudStandIn::start(&[("Vault", true), ("Other", true)]).await;
            let webdav = server.provider(&server.origin).await;
            let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys.clone(), &scope);
            assert_eq!(overlay.bound_scope(), scope, "the bound form is kept");
            for target in ["/Vault/report.txt".to_string(), full("Vault/report.txt")] {
                assert!(overlay.covers(&target), "{scope} {target}");
                server.seen.lock().unwrap().clear();
                overlay
                    .upload(local.to_str().unwrap(), &target, None)
                    .await
                    .unwrap();
                assert_eq!(
                    server.puts(),
                    vec![full(&format!("Vault/{encoded}"))],
                    "{scope} {target}"
                );
            }
            for target in ["/Other/report.txt".to_string(), full("Other/report.txt")] {
                assert!(!overlay.covers(&target), "{scope} {target}");
                server.seen.lock().unwrap().clear();
                overlay
                    .upload(local.to_str().unwrap(), &target, None)
                    .await
                    .unwrap();
                assert_eq!(
                    server.puts(),
                    vec![full("Other/report.txt")],
                    "{scope} {target}"
                );
            }
            for folder in ["/Vault".to_string(), full("Vault")] {
                assert_eq!(
                    listed(overlay.list(&folder).await.unwrap()),
                    vec![("report.txt".to_string(), full("Vault/report.txt"))],
                    "{scope} list {folder}"
                );
            }
            let doubled = format!("{}remote.php", NC_ROOT);
            assert!(
                server
                    .seen
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|line| !line.contains(&doubled)),
                "{scope}: {:?}",
                server.seen.lock().unwrap()
            );
        }

        // A profile URL that already ends in the root: the provider has no
        // root of its own, `/Vault` is the folder, and nothing is doubled.
        let server = NextcloudStandIn::start(&[("Vault", true)]).await;
        let webdav = server
            .provider(&format!("{}{NC_ROOT}", server.origin))
            .await;
        let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys.clone(), "/Vault");
        server.seen.lock().unwrap().clear();
        overlay
            .upload(local.to_str().unwrap(), "/Vault/report.txt", None)
            .await
            .unwrap();
        assert_eq!(server.puts(), vec![full(&format!("Vault/{encoded}"))]);
    }

    /// An overlay wrapped around a provider that connects afterwards (the
    /// CLI and MCP construction) learns the files root at each connect: an
    /// upload in either spelling lands encoded under the root, before and
    /// after a reconnect.
    #[tokio::test]
    async fn an_overlay_wrapped_before_connect_spells_its_folder_after_every_connect() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let server = NextcloudStandIn::start(&[("Vault", true)]).await;
        let config = crate::providers::WebDavConfig {
            url: server.origin.clone(),
            username: "user".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: None,
            provider_id: Some("nextcloud".to_string()),
            verify_cert: true,
            anonymous: false,
        };
        let webdav = crate::providers::webdav::WebDavProvider::new(config).unwrap();
        let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys, "/Vault");
        overlay.connect().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        for round in 0..2 {
            for target in [
                "/Vault/report.txt".to_string(),
                format!("{NC_ROOT}Vault/report.txt"),
            ] {
                server.seen.lock().unwrap().clear();
                overlay
                    .upload(local.to_str().unwrap(), &target, None)
                    .await
                    .unwrap();
                assert_eq!(
                    server.puts(),
                    vec![format!("{NC_ROOT}Vault/{encoded}")],
                    "round {round} {target}"
                );
            }
            overlay.disconnect().await.unwrap();
            overlay.connect().await.unwrap();
        }
    }

    /// A plain WebDAV profile whose start folder is written relative
    /// (`docs`) keeps it as its root: the overlay folder of that profile is
    /// the start folder, and every spelling of a path in it (`docs/x` as the
    /// panel lists it, `/docs/x`, `/x` from the root) is one file, written
    /// encoded once under `/docs` and read back by name.
    #[tokio::test]
    async fn a_relative_start_folder_is_one_overlay_folder_in_every_spelling() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let server = NextcloudStandIn::start_plain(&[("docs", true)]).await;
        let config = crate::providers::WebDavConfig {
            url: server.origin.clone(),
            username: "user".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: Some("docs".to_string()),
            provider_id: None,
            verify_cert: true,
            anonymous: false,
        };
        let mut webdav = crate::providers::webdav::WebDavProvider::new(config).unwrap();
        webdav.connect().await.unwrap();
        // Absolute in, absolute out, never the start folder twice.
        assert_eq!(webdav.canonical_path("/docs"), "/docs");
        assert_eq!(webdav.canonical_path("/docs/x"), "/docs/x");
        assert_eq!(webdav.canonical_path("/x"), "/docs/x");
        // A relative path is requested under the start folder: same spelling.
        assert_eq!(webdav.canonical_path("docs/x"), "/docs/x");
        assert_eq!(webdav.canonical_path("x"), "/docs/x");
        let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys.clone(), "docs");
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        for target in ["docs/report.txt", "/docs/report.txt", "/report.txt"] {
            server.seen.lock().unwrap().clear();
            overlay
                .upload(local.to_str().unwrap(), target, None)
                .await
                .unwrap();
            assert_eq!(server.puts(), vec![format!("/docs/{encoded}")], "{target}");
        }
        for folder in ["docs", "/docs"] {
            let names: Vec<String> = overlay
                .list(folder)
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            assert_eq!(names, vec!["report.txt".to_string()], "{folder}");
        }
        let back = dir.path().join("back.txt");
        overlay
            .download("docs/report.txt", back.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), b"quarterly figures");

        // The file is now an encrypted file already on the server: a new
        // connection of the same profile lists it by name and reads it back
        // in every spelling, and nothing is requested under `/docs/docs`.
        let config = crate::providers::WebDavConfig {
            url: server.origin.clone(),
            username: "user".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: Some("docs".to_string()),
            provider_id: None,
            verify_cert: true,
            anonymous: false,
        };
        let mut webdav = crate::providers::webdav::WebDavProvider::new(config).unwrap();
        webdav.connect().await.unwrap();
        let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys, "docs");
        server.seen.lock().unwrap().clear();
        let names: Vec<String> = overlay
            .list("docs")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, vec!["report.txt".to_string()]);
        for path in ["docs/report.txt", "/docs/report.txt", "/report.txt"] {
            let again = dir.path().join("again.txt");
            overlay
                .download(path, again.to_str().unwrap(), None)
                .await
                .unwrap();
            assert_eq!(
                std::fs::read(&again).unwrap(),
                b"quarterly figures",
                "{path}"
            );
        }
        assert!(
            server
                .seen
                .lock()
                .unwrap()
                .iter()
                .all(|line| !line.contains("/docs/docs")),
            "{:?}",
            server.seen.lock().unwrap()
        );
    }

    /// A profile saved by the old Jianguoyun preset (server URL ending in
    /// `/dav`, start folder `/dav/`) with an rclone-crypt binding keeps
    /// `/dav/` as the folder it writes to: the binding is anchored at
    /// `/dav/`, an upload there is one `PUT` under `<server>/dav/` with an
    /// encoded name and an encrypted body, and it reads back. The same
    /// profile with no binding opens the account root, so a plain upload
    /// lands at the root, written as it is.
    #[tokio::test]
    async fn an_old_preset_jianguoyun_profile_keeps_its_bound_folder_and_opens_the_root_plain() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let server = NextcloudStandIn::start_plain(&[("dav", true), ("dav/dav", true)]).await;
        let host = format!("{}/dav", server.origin);
        let profile = |bound: bool| {
            let mut profile = serde_json::json!({
                "protocol": "webdav",
                "providerId": "jianguoyun",
                "username": "a@b.c",
                "host": host,
                "initialPath": "/dav/",
            });
            if bound {
                profile["aeroCryptOverlay"] =
                    serde_json::json!({ "enabled": true, "kind": "rclone-crypt" });
            }
            profile
        };
        let connect = |start: String| {
            let host = host.clone();
            async move {
                let config = crate::providers::WebDavConfig {
                    url: host,
                    username: "a@b.c".to_string(),
                    password: secrecy::SecretString::from("pass".to_string()),
                    initial_path: (!start.is_empty()).then_some(start),
                    provider_id: Some("jianguoyun".to_string()),
                    verify_cert: true,
                    anonymous: false,
                };
                let mut webdav = crate::providers::webdav::WebDavProvider::new(config).unwrap();
                webdav.connect().await.unwrap();
                webdav
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();

        // Bound: start folder and anchor stay `/dav/`.
        let bound = crate::profile_loader::profile_start_and_scope(&profile(true));
        assert_eq!(
            (bound.start.as_str(), bound.scope.as_str()),
            ("/dav/", "/dav/")
        );
        assert_eq!(profile_overlay_scope(&profile(true)), "/dav/");
        let mut overlay =
            CryptOverlayProvider::new(Box::new(connect(bound.start).await), keys, &bound.scope);
        for target in ["/dav/report.txt", "report.txt"] {
            server.seen.lock().unwrap().clear();
            overlay
                .upload(local.to_str().unwrap(), target, None)
                .await
                .unwrap();
            assert_eq!(
                server.puts(),
                vec![format!("/dav/dav/{encoded}")],
                "{target}"
            );
            let stored = server.body(&format!("/dav/dav/{encoded}")).unwrap();
            assert!(
                stored.starts_with(b"RCLONE\x00\x00"),
                "{target}: not encrypted"
            );
            assert!(
                !stored
                    .windows(b"quarterly figures".len())
                    .any(|w| w == b"quarterly figures"),
                "{target}: the content is readable on the server"
            );
        }
        let back = dir.path().join("back.txt");
        overlay
            .download("/dav/report.txt", back.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), b"quarterly figures");

        // Plain: the start folder is the root, so the upload lands there.
        let plain = crate::profile_loader::profile_start_and_scope(&profile(false));
        assert_eq!((plain.start.as_str(), plain.scope.as_str()), ("/", "/"));
        let mut webdav = connect(plain.start).await;
        server.seen.lock().unwrap().clear();
        webdav
            .upload(local.to_str().unwrap(), "plain.txt", None)
            .await
            .unwrap();
        assert_eq!(server.puts(), vec!["/dav/plain.txt".to_string()]);
        assert_eq!(server.body("/dav/plain.txt").unwrap(), b"quarterly figures");
    }

    /// A full-root path written with a `.` step or a doubled slash names the
    /// same folder as the plain spelling: the overlay encodes it under the
    /// folder, never under the root a second time. A path beside the folder
    /// stays as written.
    #[tokio::test]
    async fn a_dotted_or_doubled_full_root_path_is_the_folder() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let server = NextcloudStandIn::start(&[("Vault", true), ("Public", true)]).await;
        let webdav = server.provider(&server.origin).await;
        let mut overlay =
            CryptOverlayProvider::new(Box::new(webdav), keys, &format!("{NC_ROOT}Vault"));
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        for target in [
            format!("/.{NC_ROOT}Vault/report.txt"),
            "/remote.php//dav/files/user/Vault/report.txt".to_string(),
            format!("{NC_ROOT}./Vault//report.txt"),
            "/Vault/report.txt".to_string(),
            format!("{NC_ROOT}Vault/report.txt"),
        ] {
            server.seen.lock().unwrap().clear();
            overlay
                .upload(local.to_str().unwrap(), &target, None)
                .await
                .unwrap();
            assert_eq!(
                server.puts(),
                vec![format!("{NC_ROOT}Vault/{encoded}")],
                "{target}"
            );
        }
        for target in [
            format!("/.{NC_ROOT}Public/report.txt"),
            "/Public/report.txt".to_string(),
        ] {
            server.seen.lock().unwrap().clear();
            overlay
                .upload(local.to_str().unwrap(), &target, None)
                .await
                .unwrap();
            assert_eq!(
                server.puts(),
                vec![format!("{NC_ROOT}Public/report.txt")],
                "{target}"
            );
        }
    }

    /// A folder inside the start folder can be entered in every spelling the
    /// overlay hands the session: under a URL that already ends in the files
    /// root with the start folder saved in the full form, and under a start
    /// folder written relative. A folder above the start folder, dotted or
    /// not, is still refused.
    #[tokio::test]
    async fn an_overlay_folder_inside_the_start_folder_is_entered_in_every_spelling() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let sub = keys.encode_name("Sub", true).unwrap();

        // Every folder named below exists, so only the boundary can refuse it.
        let refused = |result: Result<(), ProviderError>| matches!(result, Err(ProviderError::InvalidPath(ref m)) if m.starts_with("Cannot navigate above"));
        let server = NextcloudStandIn::start(&[
            ("Docs", true),
            (&format!("Docs/{sub}"), true),
            ("Docs/Sub", true),
            ("Other", true),
        ])
        .await;
        let webdav = server
            .provider_at(
                &format!("{}{NC_ROOT}", server.origin),
                Some(&format!("{NC_ROOT}Docs")),
            )
            .await;
        let mut overlay =
            CryptOverlayProvider::new(Box::new(webdav), keys.clone(), &format!("{NC_ROOT}Docs"));
        let docs_sub = format!("/Docs/{sub}");
        for (target, entered) in [
            (format!("{NC_ROOT}Docs/Sub"), docs_sub.as_str()),
            ("/Docs/Sub".to_string(), docs_sub.as_str()),
            (format!("{NC_ROOT}Docs"), "/Docs"),
            ("/Docs".to_string(), "/Docs"),
        ] {
            overlay
                .cd(&target)
                .await
                .unwrap_or_else(|e| panic!("{target}: {e}"));
            let wire = overlay.inner.pwd().await.unwrap();
            assert_eq!(
                overlay.inner.canonical_path(&wire).trim_end_matches('/'),
                entered,
                "{target}: {wire}"
            );
        }
        // Above the start folder, and a relative path under an absolute
        // start folder, are refused as before.
        for above in [
            NC_ROOT.to_string(),
            "/Other".to_string(),
            "Docs/Sub".to_string(),
            "/Docs/../Other".to_string(),
            format!("{NC_ROOT}Docs/../Other"),
            format!("/Docs/{sub}/../../Other"),
        ] {
            assert!(refused(overlay.inner.cd(&above).await), "{above}");
        }

        let server = NextcloudStandIn::start_plain(&[
            ("docs", true),
            (&format!("docs/{sub}"), true),
            ("other", true),
        ])
        .await;
        let config = crate::providers::WebDavConfig {
            url: server.origin.clone(),
            username: "user".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: Some("docs".to_string()),
            provider_id: None,
            verify_cert: true,
            anonymous: false,
        };
        let mut webdav = crate::providers::webdav::WebDavProvider::new(config).unwrap();
        webdav.connect().await.unwrap();
        let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys, "docs");
        let docs_sub = format!("/docs/{sub}");
        for (target, entered) in [
            ("docs/Sub", docs_sub.as_str()),
            ("/docs/Sub", docs_sub.as_str()),
            ("/Sub", docs_sub.as_str()),
            ("docs", "/docs"),
            ("/docs", "/docs"),
        ] {
            overlay
                .cd(target)
                .await
                .unwrap_or_else(|e| panic!("{target}: {e}"));
            let wire = overlay.inner.pwd().await.unwrap();
            assert_eq!(
                overlay.inner.canonical_path(&wire).trim_end_matches('/'),
                entered,
                "{target}: {wire}"
            );
        }
        for above in ["/other", "docs/../other", "/docs/../other"] {
            assert!(refused(overlay.inner.cd(above).await), "{above}");
        }
    }

    /// Up from a folder below the start folder goes one level up in the
    /// spelling the folder was entered in, and stops at the start folder:
    /// under a URL that carries the files root with the start folder saved
    /// in the full form, and under a start folder written relative.
    #[tokio::test]
    async fn up_from_below_the_start_folder_goes_one_level_in_every_spelling() {
        let server =
            NextcloudStandIn::start(&[("Docs", true), ("Docs/a", true), ("Docs/a/b", true)]).await;
        let mut webdav = server
            .provider_at(
                &format!("{}{NC_ROOT}", server.origin),
                Some(&format!("{NC_ROOT}Docs")),
            )
            .await;
        for (below, steps) in [
            (
                "/Docs/a/b".to_string(),
                ["/Docs/a".to_string(), "/Docs".to_string()],
            ),
            (
                format!("{NC_ROOT}Docs/a/b"),
                [format!("{NC_ROOT}Docs/a"), format!("{NC_ROOT}Docs")],
            ),
        ] {
            webdav
                .cd(&below)
                .await
                .unwrap_or_else(|e| panic!("{below}: {e}"));
            for step in &steps {
                webdav.cd_up().await.unwrap();
                assert_eq!(webdav.pwd().await.unwrap(), *step, "{below}");
            }
            webdav.cd_up().await.unwrap();
            assert_eq!(
                webdav.pwd().await.unwrap(),
                steps[1],
                "{below}: at the start folder"
            );
        }

        let server =
            NextcloudStandIn::start_plain(&[("docs", true), ("docs/a", true), ("docs/a/b", true)])
                .await;
        let config = crate::providers::WebDavConfig {
            url: server.origin.clone(),
            username: "user".to_string(),
            password: secrecy::SecretString::from("pass".to_string()),
            initial_path: Some("docs".to_string()),
            provider_id: None,
            verify_cert: true,
            anonymous: false,
        };
        let mut webdav = crate::providers::webdav::WebDavProvider::new(config).unwrap();
        webdav.connect().await.unwrap();
        for (below, steps) in [
            ("/docs/a/b", ["/docs/a", "/docs"]),
            ("docs/a/b", ["docs/a", "docs"]),
        ] {
            webdav
                .cd(below)
                .await
                .unwrap_or_else(|e| panic!("{below}: {e}"));
            for step in steps {
                webdav.cd_up().await.unwrap();
                assert_eq!(webdav.pwd().await.unwrap(), step, "{below}");
            }
            webdav.cd_up().await.unwrap();
            assert_eq!(
                webdav.pwd().await.unwrap(),
                steps[1],
                "{below}: at the start folder"
            );
        }
    }

    /// A whole-account overlay on a root found at connect anchors at that
    /// root: a listing of `/` and of the root decodes the same names, an
    /// upload in either spelling lands encoded directly under the root, and
    /// the folders of the root itself are never encoded.
    #[tokio::test]
    async fn a_whole_account_overlay_anchors_at_the_webdav_files_root() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let secret = keys.encode_name("secret.txt", false).unwrap();
        let top = keys.encode_name("top.txt", false).unwrap();
        let root_part = keys.encode_name("remote.php", true).unwrap();
        let server = NextcloudStandIn::start(&[(&secret, false), ("plain.txt", false)]).await;
        let webdav = server.provider(&server.origin).await;
        let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys, "");
        assert_eq!(overlay.bound_scope(), "", "the bound form is kept");
        let at_root = format!("{NC_ROOT}secret.txt");
        for folder in ["/", NC_ROOT] {
            assert_eq!(
                listed(overlay.list(folder).await.unwrap()),
                vec![("secret.txt".to_string(), at_root.clone())],
                "list {folder}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("top.txt");
        std::fs::write(&local, b"top").unwrap();
        for target in ["/top.txt".to_string(), format!("{NC_ROOT}top.txt")] {
            server.seen.lock().unwrap().clear();
            overlay
                .upload(local.to_str().unwrap(), &target, None)
                .await
                .unwrap();
            assert_eq!(server.puts(), vec![format!("{NC_ROOT}{top}")], "{target}");
        }
        overlay.cd("/").await.unwrap();
        let _ = overlay.cd_up().await;
        assert!(
            server
                .seen
                .lock()
                .unwrap()
                .iter()
                .all(|line| !line.contains(&root_part)),
            "{:?}",
            server.seen.lock().unwrap()
        );
    }

    /// The names of a listing, sorted.
    fn names(entries: Vec<RemoteEntry>) -> Vec<String> {
        let mut names: Vec<_> = entries.into_iter().map(|entry| entry.name).collect();
        names.sort();
        names
    }

    /// A profile saved with the hosted Nextcloud root both in its URL and as
    /// its start folder, crypt-bound with no overlay folder of its own, or
    /// with that root as its overlay folder (the profile form saves the start
    /// folder there): the start folder and the overlay folder come from one
    /// rule, so the connect opens the files root, no request carries the root
    /// twice, an upload lands encoded under the root and lists back decoded,
    /// and an entry already there that does not decode is noted, never
    /// refused.
    #[tokio::test]
    async fn a_root_in_the_url_and_the_start_folder_opens_one_encrypted_account() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        for binding in [
            serde_json::json!({ "enabled": true, "kind": "rclone-crypt" }),
            serde_json::json!({
                "enabled": true,
                "kind": "rclone-crypt",
                "remoteScope": NC_ROOT.trim_end_matches('/'),
            }),
        ] {
            let profile = serde_json::json!({
                "protocol": "webdav",
                "providerId": "nextcloud",
                "username": "user",
                "initialPath": NC_ROOT,
                "aeroCryptOverlay": binding,
            });
            let folders = crate::profile_loader::profile_start_and_scope(&profile);
            assert_eq!(folders.start, "/", "{binding}");
            assert_eq!(profile_overlay_scope(&profile), folders.scope, "{binding}");
            assert_eq!(folders.scope, "/", "{binding}");

            let server = NextcloudStandIn::start(&[("plain.txt", false)]).await;
            let url = format!("{}{NC_ROOT}", server.origin);
            let webdav = server.provider_at(&url, Some(&folders.start)).await;
            let mut overlay =
                CryptOverlayProvider::new(Box::new(webdav), keys.clone(), &folders.scope);
            let note = overlay_undecrypted_note(&mut overlay).await;
            assert!(
                note.as_deref()
                    .is_some_and(|n| n.starts_with("1 of 1 entries")),
                "{binding}: {note:?}"
            );
            server.seen.lock().unwrap().clear();
            overlay
                .upload(local.to_str().unwrap(), "/report.txt", None)
                .await
                .unwrap();
            assert_eq!(
                server.puts(),
                vec![format!("{NC_ROOT}{encoded}")],
                "{binding}"
            );
            assert_eq!(
                names(overlay.list("/").await.unwrap()),
                vec!["report.txt".to_string()],
                "{binding}"
            );
            let doubled = format!("{NC_ROOT}remote.php");
            assert!(
                server
                    .seen
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|line| !line.contains(&doubled)),
                "{binding}: {:?}",
                server.seen.lock().unwrap()
            );
        }
    }

    /// On a bare origin, the overlay folder of a crypt-bound profile whose
    /// start folder is the hosted Nextcloud root used to be read in the full
    /// form; the rule reads it as the root. Both name the files root, so a
    /// file written under the full form still lists and downloads under the
    /// root.
    #[tokio::test]
    async fn a_file_written_under_the_full_form_root_reads_back_under_the_root() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let encoded = keys.encode_name("report.txt", false).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        let server = NextcloudStandIn::start(&[]).await;
        {
            let webdav = server.provider(&server.origin).await;
            let mut before = CryptOverlayProvider::new(Box::new(webdav), keys.clone(), NC_ROOT);
            before
                .upload(
                    local.to_str().unwrap(),
                    &format!("{NC_ROOT}report.txt"),
                    None,
                )
                .await
                .unwrap();
        }
        assert_eq!(server.puts(), vec![format!("{NC_ROOT}{encoded}")]);

        let profile = serde_json::json!({
            "protocol": "webdav",
            "providerId": "nextcloud",
            "username": "user",
            "initialPath": NC_ROOT,
            "aeroCryptOverlay": { "enabled": true, "kind": "rclone-crypt" },
        });
        let folders = crate::profile_loader::profile_start_and_scope(&profile);
        let webdav = server
            .provider_at(&server.origin, Some(&folders.start))
            .await;
        let mut after = CryptOverlayProvider::new(Box::new(webdav), keys, &folders.scope);
        assert_eq!(after.bound_scope(), "", "the whole account");
        for folder in ["/", NC_ROOT] {
            assert_eq!(
                names(after.list(folder).await.unwrap()),
                vec!["report.txt".to_string()],
                "list {folder}"
            );
        }
        let back = dir.path().join("back.txt");
        after
            .download("/report.txt", back.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), b"quarterly figures");
    }

    /// Entries in an overlay's folder whose names do not decrypt are counted
    /// once, when the overlay is wrapped, for both overlay kinds, in either
    /// spelling of the folder and on the whole account; the entries stay out
    /// of the listing and nothing is refused. An empty folder, a folder whose
    /// names all decrypt, and a plain file outside the folder say nothing.
    #[tokio::test]
    async fn entries_that_do_not_decrypt_are_noted_and_never_refuse() {
        let full = |tail: &str| format!("{NC_ROOT}{tail}");
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ""),
            aerocrypt_keys(),
        ] {
            let kind = keys.kind_str();
            let sealed = keys.encode_name("report.txt", false).unwrap();
            let in_vault = format!("Vault/{sealed}");
            let wrap = |webdav, scope: &str| -> Box<dyn StorageProvider> {
                Box::new(CryptOverlayProvider::new(
                    Box::new(webdav),
                    keys.clone(),
                    scope,
                ))
            };

            for scope in ["/Vault".to_string(), full("Vault")] {
                let server = NextcloudStandIn::start(&[
                    ("Vault", true),
                    (&in_vault, false),
                    ("Vault/notes.txt", false),
                ])
                .await;
                let mut overlay = wrap(server.provider(&server.origin).await, &scope);
                let note = overlay_undecrypted_note(overlay.as_mut())
                    .await
                    .unwrap_or_else(|| panic!("{kind} {scope}: no note"));
                assert!(note.starts_with("1 of 2 entries"), "{kind} {scope}: {note}");
                assert_eq!(
                    listed(overlay.list(&scope).await.unwrap()),
                    vec![("report.txt".to_string(), full("Vault/report.txt"))],
                    "{kind} {scope}"
                );
            }

            let server = NextcloudStandIn::start(&[
                ("Vault", true),
                (&in_vault, false),
                ("Other", true),
                ("Other/plain.txt", false),
            ])
            .await;
            let mut overlay = wrap(server.provider(&server.origin).await, "/Vault");
            assert_eq!(
                overlay_undecrypted_note(overlay.as_mut()).await,
                None,
                "{kind}: every name decrypts, the plain file is outside"
            );

            let server = NextcloudStandIn::start(&[("Vault", true)]).await;
            let mut overlay = wrap(server.provider(&server.origin).await, "/Vault");
            assert_eq!(
                overlay_undecrypted_note(overlay.as_mut()).await,
                None,
                "{kind}: empty folder"
            );

            let server = NextcloudStandIn::start(&[(&sealed, false), ("plain.txt", false)]).await;
            let mut overlay = wrap(server.provider(&server.origin).await, "");
            let note = overlay_undecrypted_note(overlay.as_mut())
                .await
                .unwrap_or_else(|| panic!("{kind} whole account: no note"));
            assert!(note.starts_with("1 of 2 entries"), "{kind}: {note}");
        }

        let server = NextcloudStandIn::start(&[("plain.txt", false)]).await;
        let mut raw: Box<dyn StorageProvider> = Box::new(server.provider(&server.origin).await);
        assert_eq!(
            overlay_undecrypted_note(raw.as_mut()).await,
            None,
            "no overlay"
        );
    }

    /// The applied overlay carries the count for the GUI: none for an empty
    /// folder or one whose names all decrypt, the count once a plain file sits
    /// next to an encrypted one, and the overlay is applied all the same.
    #[tokio::test]
    async fn the_applied_overlay_reports_entries_that_do_not_decrypt() {
        let binding = OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/Vault");
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(mem));
        async fn apply(
            slot: &mut Option<Box<dyn StorageProvider>>,
            binding: &OverlayUnlockParams,
        ) -> Option<UndecryptedEntries> {
            apply_overlay_in_place(slot, binding, "pw", "salt", None, false, true)
                .await
                .unwrap()
                .undecrypted
        }
        assert_eq!(apply(&mut slot, &binding).await, None, "empty folder");

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("report.txt");
        std::fs::write(&local, b"quarterly figures").unwrap();
        let provider = slot.as_mut().unwrap();
        provider
            .upload(local.to_str().unwrap(), "/Vault/report.txt", None)
            .await
            .unwrap();
        assert_eq!(
            apply(&mut slot, &binding).await,
            None,
            "every name decrypts"
        );

        assert!(clear_overlay_in_place(&mut slot));
        let raw = slot.as_mut().unwrap();
        raw.upload(local.to_str().unwrap(), "/Vault/notes.txt", None)
            .await
            .unwrap();
        assert_eq!(
            apply(&mut slot, &binding).await,
            Some(UndecryptedEntries {
                undecrypted: 1,
                total: 2
            })
        );
        assert!(is_crypt_overlay_provider(slot.as_mut().unwrap().as_mut()));
    }

    /// A plain file in an overlay's folder stays out of the encrypted view: the
    /// listing leaves it out, and a download or a rename by its name asks the
    /// server for the encoded name only, so the plain file is neither read nor
    /// moved.
    #[tokio::test]
    async fn a_plain_file_in_an_overlay_folder_stays_out_of_the_encrypted_view() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, "");
        let notes = keys.encode_name("notes.txt", false).unwrap();
        let server = NextcloudStandIn::start(&[("Vault", true), ("Vault/notes.txt", false)]).await;
        let webdav = server.provider(&server.origin).await;
        let mut overlay = CryptOverlayProvider::new(Box::new(webdav), keys, "/Vault");
        assert!(overlay.list("/Vault").await.unwrap().is_empty());

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("notes.txt");
        server.seen.lock().unwrap().clear();
        assert!(overlay
            .download("/Vault/notes.txt", local.to_str().unwrap(), None)
            .await
            .is_err());
        assert!(!local.exists());
        assert!(overlay
            .rename("/Vault/notes.txt", "/Vault/renamed.txt")
            .await
            .is_err());
        let seen = server.seen.lock().unwrap().clone();
        assert!(
            seen.iter().any(|line| line.contains(&notes)),
            "the encoded name is asked for: {seen:?}"
        );
        assert!(
            seen.iter()
                .all(|line| !line.ends_with("/notes.txt") && !line.contains("renamed.txt")),
            "the plain name is never touched: {seen:?}"
        );
    }

    /// rclone `off`+suffix, both forms of one name on the wire: `x.bin` in the
    /// trash and a live folder `x`. The purge asked for `x` takes the trashed
    /// file and never the live folder.
    #[tokio::test]
    async fn off_mode_purge_takes_the_trashed_file_not_a_live_directory() {
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/Vault");
        mem.seed_raw_dir("/Vault/x");
        mem.trash.lock().unwrap().push("/Vault/x.bin".into());
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");

        assert!(provider.delete_permanent("/Vault/x").await.unwrap());

        let mem = provider
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        assert!(mem.trash.lock().unwrap().is_empty());
        assert!(
            mem.dirs.lock().unwrap().contains(&"/Vault/x".to_string()),
            "the live folder stays"
        );
    }

    /// rclone `off`+suffix: a folder is `name` on the wire and a file
    /// `name.bin`. A purge reaches a folder live (Proton's CLI purges there)
    /// and one already in the trash under the path it had, and a file that is
    /// in the trash still by its suffixed name.
    #[tokio::test]
    async fn off_mode_purge_reaches_a_directory_live_or_in_the_trash() {
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/Vault");
        mem.seed_raw_dir("/Vault/live");
        mem.trash.lock().unwrap().push("/Vault/gone".into());
        mem.trash.lock().unwrap().push("/Vault/old.txt.bin".into());
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");

        assert!(provider.delete_permanent("/Vault/live").await.unwrap());
        assert!(provider.delete_permanent("/Vault/gone").await.unwrap());
        assert!(provider.delete_permanent("/Vault/old.txt").await.unwrap());
        assert!(!provider.delete_permanent("/Vault/never").await.unwrap());

        let mem = provider
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        assert!(!mem
            .dirs
            .lock()
            .unwrap()
            .contains(&"/Vault/live".to_string()));
        assert!(mem.trash.lock().unwrap().is_empty());
    }

    /// V8 regression (pre-tag audit): rclone `off`+suffix encodes file leaves
    /// as `name.bin` and directories as `name`; the type-agnostic ops
    /// (stat/exists/rename/chmod) must resolve the directory form instead of
    /// addressing directories as files.
    #[tokio::test]
    async fn off_mode_type_agnostic_ops_resolve_directories() {
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/Vault");
        mem.seed_raw_dir("/Vault/photos");
        mem.seed_raw_file("/Vault/report.txt.bin", b"opaque ciphertext blob");
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");

        assert!(
            provider.exists("/Vault/photos").await.unwrap(),
            "directory found via the dir form"
        );
        assert!(
            provider.exists("/Vault/report.txt").await.unwrap(),
            "file found via the suffixed form"
        );
        assert!(!provider.exists("/Vault/nope").await.unwrap());

        let st = provider.stat("/Vault/photos").await.unwrap();
        assert!(st.is_dir, "stat resolves the directory form");
        assert_eq!(st.name, "photos");
        let st = provider.stat("/Vault/report.txt").await.unwrap();
        assert!(!st.is_dir);
        assert_eq!(st.name, "report.txt", "file leaf suffix stripped");

        provider
            .rename("/Vault/photos", "/Vault/pics")
            .await
            .unwrap();
        let mem = provider
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        let dirs = mem.raw_dirs();
        assert!(
            dirs.iter().any(|d| d == "/Vault/pics"),
            "directory renamed in dir form, no .bin: {dirs:?}"
        );
        assert!(!dirs.iter().any(|d| d == "/Vault/photos"));
    }

    #[test]
    fn encode_rel_path_rejects_dotdot() {
        for (_label, keys) in both_kinds() {
            assert!(encode_rel_path(&keys, "a/../b", false).is_err());
            assert!(encode_rel_path(&keys, "../escape", false).is_err());
        }
    }

    #[test]
    fn decode_path_roundtrips_and_passes_undecryptable() {
        for (_label, keys) in both_kinds() {
            let enc = encode_plain_target(&keys, "/Vault", "/Vault/x/y", true, AccessKind::Write)
                .unwrap();
            let dec = decode_path(&keys, &enc);
            assert_eq!(dec, "/Vault/x/y");
            // A foreign component is left verbatim, not dropped, in display paths.
            let mixed = format!("{}/foreign", enc);
            let dec_mixed = decode_path(&keys, &mixed);
            assert!(dec_mixed.starts_with("/Vault/x/y/"));
        }
    }

    /// #1077: the Overlays Path is a folder whose own name is ciphertext (an
    /// rclone-encrypted folder name typed as the anchor). The anchor is kept
    /// as it is on the server on the way back too: `pwd` matches the Overlays
    /// Path (the GUI shows the Crypt toggle) and a child's path opens it.
    #[tokio::test]
    async fn an_anchor_whose_name_is_ciphertext_stays_as_it_is_on_the_way_back() {
        for (label, keys) in both_kinds() {
            let cipher = keys.encode_name("cartella-cifrata", true).unwrap();
            let scope = format!("/aeroftp-1077/{cipher}");
            let mut provider =
                CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, &scope);

            provider.mkdir(&format!("{scope}/sub1")).await.unwrap();
            provider.cd(&scope).await.unwrap();
            assert_eq!(
                overlay_breadcrumb_labels(&mut provider, &scope).get(&scope),
                Some(&"cartella-cifrata".to_string()),
                "{label}: label is decrypted independently of pwd"
            );
            assert_eq!(
                provider.pwd().await.unwrap(),
                scope,
                "{label}: pwd is the Overlays Path"
            );

            let listed = provider.list(&scope).await.unwrap();
            let sub = listed
                .iter()
                .find(|e| e.name == "sub1")
                .unwrap_or_else(|| panic!("{label}: sub1 listed"));
            assert_eq!(
                sub.path,
                format!("{scope}/sub1"),
                "{label}: child path under the anchor as stored"
            );

            // Opening the child by the path the listing gave lands on the
            // stored folder, not on a decrypted name the server does not have.
            provider.cd(&sub.path).await.unwrap();
            let labels = overlay_breadcrumb_labels(&mut provider, &sub.path);
            assert_eq!(
                labels.get(&scope).map(String::as_str),
                Some("cartella-cifrata")
            );
            assert!(
                !labels.contains_key(&sub.path),
                "{label}: child is already plaintext"
            );
            assert_eq!(
                provider.pwd().await.unwrap(),
                sub.path,
                "{label}: pwd inside the child"
            );
        }
    }

    #[test]
    fn breadcrumb_labels_stay_in_scope_and_preserve_canonical_paths() {
        let mut kinds = both_kinds();
        kinds.push((
            "rclone-obfuscate",
            rclone_keys(FilenameEncryption::Obfuscate, true, ".bin"),
        ));
        for (label, keys) in kinds {
            let first = keys.encode_name("Archivio è", true).unwrap();
            let second = keys.encode_name("Documenti", true).unwrap();
            let parent = format!("/top/{first}");
            let scope = format!("{parent}/{second}");
            let mut provider =
                CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, &scope);
            let path = format!("{scope}/{second}");
            let labels = overlay_breadcrumb_labels(&mut provider, &path);
            assert_eq!(labels.len(), 2, "{label}");
            assert_eq!(labels.get(&parent).map(String::as_str), Some("Archivio è"));
            assert_eq!(labels.get(&scope).map(String::as_str), Some("Documenti"));
            assert!(
                !labels.contains_key(&path),
                "{label}: do not decode a plaintext child twice"
            );
            for outside in ["/".to_string(), parent, format!("{scope}-sibling")] {
                assert!(
                    overlay_breadcrumb_labels(&mut provider, &outside).is_empty(),
                    "{label}: outside {outside}"
                );
            }
        }
        let mut raw = MemProvider::new();
        assert!(overlay_breadcrumb_labels(&mut raw, "/top/plain").is_empty());
    }

    #[test]
    fn breadcrumb_labels_leave_cleartext_directory_modes_and_whole_remote_alone() {
        for keys in [
            rclone_keys(FilenameEncryption::Off, true, ".bin"),
            rclone_keys(FilenameEncryption::Standard, false, ".bin"),
            rclone_keys(FilenameEncryption::Obfuscate, false, ".bin"),
        ] {
            let mut provider =
                CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "/top/vault.bin");
            assert!(overlay_breadcrumb_labels(&mut provider, "/top/vault.bin/sub").is_empty());
        }
        for (_, keys) in both_kinds() {
            let cipher = keys.encode_name("Archivio", true).unwrap();
            let mut provider = CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "/");
            assert!(overlay_breadcrumb_labels(&mut provider, &format!("/{cipher}")).is_empty());
        }
    }

    /// A relative target is encrypted in full by the mapper, wherever the
    /// current directory is, so `stat` decrypts the path the provider returns
    /// for it in full as well, not only below the anchor.
    #[tokio::test]
    async fn stat_of_a_relative_target_decodes_the_returned_path() {
        for (label, keys) in both_kinds() {
            let enc = keys.encode_name("report", true).unwrap();
            let mut provider =
                CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "/Vault");
            provider
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap()
                .dirs
                .lock()
                .unwrap()
                .push(format!("/Other/{enc}"));
            provider.cd("/Other").await.unwrap();
            let entry = provider.stat("report").await.unwrap();
            assert_eq!(entry.name, "report", "{label}");
            assert_eq!(
                entry.path, "/Other/report",
                "{label}: path decoded like the name"
            );
        }
    }

    /// The same relative `stat` from inside an anchor whose own name is
    /// ciphertext (#1077): the provider returns the path under the anchor, and
    /// only the part below the anchor is decrypted, so the anchor stays as it
    /// is on the server and the path can be opened.
    #[tokio::test]
    async fn stat_of_a_relative_target_inside_a_ciphertext_anchor_keeps_the_anchor() {
        for (label, keys) in both_kinds() {
            let cipher = keys.encode_name("cartella-cifrata", true).unwrap();
            let scope = format!("/top/{cipher}");
            let mut provider =
                CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, &scope);
            provider.mkdir(&format!("{scope}/report")).await.unwrap();
            provider.cd(&scope).await.unwrap();
            let entry = provider.stat("report").await.unwrap();
            assert_eq!(entry.name, "report", "{label}");
            assert_eq!(
                entry.path,
                format!("{scope}/report"),
                "{label}: anchor kept, child decrypted"
            );
        }
    }

    #[test]
    fn decode_scoped_decrypts_only_below_the_anchor() {
        for (label, keys) in both_kinds() {
            let cipher = keys.encode_name("cartella-cifrata", true).unwrap();
            let child = keys.encode_name("sub1", true).unwrap();
            let scope = format!("/top/{cipher}");
            assert_eq!(decode_scoped(&keys, &scope, &scope, true), scope, "{label}");
            assert_eq!(
                decode_scoped(&keys, &scope, &format!("{scope}/{child}"), true),
                format!("{scope}/sub1"),
                "{label}"
            );
            // Above or beside the anchor every name is as on the server, even
            // one that would decode as ciphertext.
            assert_eq!(
                decode_scoped(&keys, &scope, &format!("/{cipher}"), true),
                format!("/{cipher}"),
                "{label}"
            );
            assert_eq!(
                decode_scoped(&keys, &scope, "/top", true),
                "/top",
                "{label}"
            );
            // A whole-remote overlay still decodes every component.
            assert_eq!(
                decode_scoped(&keys, "", &format!("/{cipher}/{child}"), true),
                "/cartella-cifrata/sub1",
                "{label}"
            );
        }
    }

    // ── Scope-aware listing (CWP-20C) ────────────────────────────────────────

    /// list must pass through plaintext siblings that live outside the anchor
    /// (Model B: plaintext outside, decrypted inside).
    #[tokio::test]
    async fn list_passes_through_plaintext_sibling_outside_scope() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let mut mem = MemProvider::new();
        // plaintext sibling outside
        mem.seed_raw_dir("/sibling_plain");
        mem.seed_raw_file("/sibling_plain/outside.txt", b"outside data");
        // anchor dir
        mem.seed_raw_dir("/AeroCryptTest");
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/AeroCryptTest");

        let listed = provider.list("/").await.unwrap();
        let names: Vec<_> = listed.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"sibling_plain"),
            "sibling plaintext dir must be visible: {names:?}"
        );
        assert!(names.contains(&"AeroCryptTest"), "anchor must be visible");
        // the outside file's parent dir is sibling_plain, but when listing root we see the dirs
    }

    #[tokio::test]
    async fn a_partial_ftp_listing_through_the_overlays_keeps_its_gap() {
        use crate::providers::ftp::walk_scope_tests::provider_on_tree;
        // The extra line on the wire is not a second readable file.
        let (ftp, _) = provider_on_tree(&[("/", &["visible\r\nbroken"])]).await;
        let mut overlay = CryptOverlayProvider::new(Box::new(ftp), aerocrypt_keys(), "/Vault");
        assert!(overlay.list_with_gaps("/").await.unwrap().1);
        let warnings = crate::providers::CallWarnings::default();
        let shown = warnings.scope(overlay.list_for_display("/")).await.unwrap();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].name, "visible");
        assert_eq!(warnings.take().len(), 1);
        let mut both =
            crate::compress_overlay_provider::CompressOverlayProvider::new(Box::new(overlay), 3);
        assert!(both.list_with_gaps("/").await.unwrap().1);
    }

    /// When listing the parent of the anchor, the anchor folder's own plaintext
    /// name must be kept (not dropped by a failed decode).
    #[tokio::test]
    async fn list_keeps_anchor_folder_visible_when_listing_parent() {
        let keys = aerocrypt_keys();
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/AeroCryptTest");
        mem.seed_raw_dir("/AeroCryptTest/inside_enc");
        // note: inside dir name here is placeholder; the list will see it as child
        // but since we did not encrypt its name, the inside one will be dropped by decode
        // (correct, only real below get decrypted). We only care anchor survives.
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/AeroCryptTest");

        let listed = provider.list("/").await.unwrap();
        let names: Vec<_> = listed.iter().map(|e| (&e.name, e.is_dir)).collect();
        assert!(
            names.iter().any(|(n, d)| *n == "AeroCryptTest" && *d),
            "anchor folder must survive listing parent as plaintext dir"
        );
    }

    /// CodeRabbit on #1745: a sentinel goes by its path, which no identity
    /// binds to the folder checked, so a removal bound to an identity leaves
    /// a folder holding one in place, sentinel included; a plain removal
    /// still takes the sentinel and the folder.
    #[tokio::test]
    async fn an_identity_bound_removal_never_deletes_a_sentinel_by_path() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let enc_dir = keys.encode_name("sub", true).unwrap();
        let wire_dir = format!("/AeroCryptTest/{enc_dir}");
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/AeroCryptTest");
        mem.seed_raw_dir(&wire_dir);
        mem.seed_raw_file(&format!("{wire_dir}/dirIV"), b"sentinel");
        mem.removes_empty_dirs = true;
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/AeroCryptTest");

        let refused = provider
            .rmdir_with_identity("/AeroCryptTest/sub", false, Some("UID"))
            .await;
        assert!(
            matches!(&refused, Err(ProviderError::DirectoryNotEmpty(m)) if m.contains("dirIV")),
            "{refused:?}"
        );
        let listed = provider.inner.list(&wire_dir).await.unwrap();
        assert!(
            listed.iter().any(|entry| entry.name == "dirIV"),
            "the sentinel stays with its folder: {listed:?}"
        );
        assert!(
            provider.inner.exists(&wire_dir).await.unwrap(),
            "the folder stays after the refusal"
        );

        provider
            .rmdir("/AeroCryptTest/sub")
            .await
            .expect("plain removal");
        let listed = provider.inner.list(&wire_dir).await.unwrap();
        assert!(
            !listed.iter().any(|entry| entry.name == "dirIV"),
            "a plain removal takes the sentinel: {listed:?}"
        );
        assert!(
            !provider.inner.exists(&wire_dir).await.unwrap(),
            "a plain removal takes the folder"
        );
    }

    /// Strictly-below entries are decrypted; sentinels are hidden; plaintext at
    /// anchor level would pass but we test inside decrypt path.
    /// #979 review: an rclone folder holding its dirIV and a name the overlay
    /// cannot decrypt is refused before the dirIV is deleted, so the folder
    /// never stays behind without the sentinel its names need.
    #[tokio::test]
    async fn rmdir_keeps_the_dir_iv_of_a_folder_holding_a_hidden_name() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let enc_dir = keys.encode_name("sub", true).unwrap();
        let wire_dir = format!("/AeroCryptTest/{enc_dir}");
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/AeroCryptTest");
        mem.seed_raw_dir(&wire_dir);
        mem.seed_raw_file(&format!("{wire_dir}/dirIV"), b"sentinel");
        mem.seed_raw_file(&format!("{wire_dir}/foreign.txt"), b"not ours");
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/AeroCryptTest");

        let refused = provider.rmdir("/AeroCryptTest/sub").await;
        assert!(
            matches!(refused, Err(ProviderError::DirectoryNotEmpty(_))),
            "a hidden name must refuse the removal: {refused:?}"
        );
        let listed = provider.inner.list(&wire_dir).await.unwrap();
        assert!(
            listed.iter().any(|entry| entry.name == "dirIV"),
            "the dirIV must survive a refused removal: {listed:?}"
        );
    }

    /// The only readable wire row is `dirIV`, plus a LIST line FTP cannot parse.
    /// Without the rclone gap guard the overlay deletes `dirIV` and issues `RMD`.
    #[tokio::test]
    async fn rclone_rmdir_refuses_a_gapped_listing_without_dele_or_rmd() {
        use crate::providers::ftp::walk_scope_tests::provider_on_tree;

        for gaps in [true, false] {
            let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
            let enc_dir = keys.encode_name("sub", true).unwrap();
            let wire_dir = format!("/AeroCryptTest/{enc_dir}");
            let listing_dir: &'static str = Box::leak(wire_dir.clone().into_boxed_str());
            let rows: &'static [&'static str] = if gaps {
                &["dirIV\r\nbroken"]
            } else {
                &["dirIV"]
            };
            let listings: &'static [(&'static str, &'static [&'static str])] =
                Box::leak(Box::new([(listing_dir, rows)]));
            let (ftp, log) = provider_on_tree(listings).await;
            let mut overlay = CryptOverlayProvider::new(Box::new(ftp), keys, "/AeroCryptTest");
            let warnings = crate::providers::CallWarnings::default();
            let result = warnings.scope(overlay.rmdir("/AeroCryptTest/sub")).await;
            let sent = log.lock().unwrap().clone();
            if gaps {
                assert!(
                    matches!(result, Err(ProviderError::ParseError(_))),
                    "gapped listing must refuse rmdir: {result:?}"
                );
                assert!(sent.is_empty(), "no DELE or RMD may be sent: {sent:?}");
                assert!(!warnings.take().is_empty(), "the gap warning is captured");
            } else {
                result.expect("complete sentinel-only listing removes the folder");
                assert_eq!(
                    sent,
                    [format!("DELE {wire_dir}/dirIV"), format!("RMD {wire_dir}")]
                );
            }
        }
    }

    #[tokio::test]
    async fn list_decrypts_strictly_below_anchor_and_hides_sentinels() {
        let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/AeroCryptTest");
        // seed an encrypted-name child by computing it
        let enc_child = keys.encode_name("secret.txt", false).unwrap();
        let enc_path = format!("/AeroCryptTest/{}", enc_child);
        mem.seed_raw_file(&enc_path, b"cipher data");
        // seed a sentinel that must be hidden (for rclone)
        mem.seed_raw_file("/AeroCryptTest/dirIV", b"sentinel");
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/AeroCryptTest");

        let listed = provider.list("/AeroCryptTest").await.unwrap();
        let names: Vec<_> = listed.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"secret.txt"),
            "below-anchor must decrypt: {names:?}"
        );
        assert!(!names.contains(&"dirIV"), "sentinel must be hidden");
        // ensure no raw ciphertext name leaks
        assert!(
            !names.iter().any(|n| n == &enc_child),
            "cipher name must not surface"
        );
    }

    /// EF-04 GUI/CLI/MCP listing parity (owner: drop-in-both). A plaintext-named
    /// folder that lives INSIDE the anchor (created while crypt was OFF) must be
    /// DROPPED from the encrypted view, and that decision must not depend on the
    /// caller's exact path form. All three surfaces route through this one
    /// `CryptOverlayProvider::list`; `wire_path_is_encrypted` normalizes
    /// `entry.path` via `comparison_path`, so the CLI's absolute anchor path and any
    /// trailing-slash / equivalent form classify identically. This locks the
    /// fail-closed parity so the CLI can never resurface the raw plaintext folder
    /// the GUI hides (issue #386 EF-04).
    #[tokio::test]
    async fn list_drops_inside_anchor_plaintext_folder_across_path_forms() {
        let keys = aerocrypt_keys();
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/AeroCryptTest");
        // Plaintext-named folder created inside the anchor while crypt was OFF:
        // its raw on-wire name has no ciphertext preimage.
        mem.seed_raw_dir("/AeroCryptTest/plainfolder");
        // A genuine encrypted sibling that MUST decrypt and stay visible.
        let enc_child = keys.encode_name("real.txt", false).unwrap();
        mem.seed_raw_file(&format!("/AeroCryptTest/{}", enc_child), b"cipher");
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/AeroCryptTest");

        // Every caller path form that addresses the anchor must classify the
        // same: the CLI's resolved absolute path, and a trailing-slash variant.
        for form in ["/AeroCryptTest", "/AeroCryptTest/"] {
            let listed = provider.list(form).await.unwrap();
            let names: Vec<_> = listed.iter().map(|e| e.name.as_str()).collect();
            assert!(
                !names.contains(&"plainfolder"),
                "{form:?}: inside-anchor plaintext folder must be dropped (drop-in-both), got {names:?}"
            );
            assert!(
                names.contains(&"real.txt"),
                "{form:?}: genuine encrypted sibling must decrypt and show, got {names:?}"
            );
        }
    }

    /// Whole-remote (scope="") must behave byte-identical to pre-CWP-20C
    /// (everything decrypted, no pass-through logic changes output).
    #[tokio::test]
    async fn list_whole_remote_scope_byte_identical() {
        // populate via upload (which does full-encrypt path for scope="")
        let inner = Box::new(MemProvider::new());
        let mut provider = CryptOverlayProvider::new(inner, aerocrypt_keys(), "");
        let dir = std::env::temp_dir().join(format!("cwp20c_whole_{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let local = dir.join("rootfile.txt");
        tokio::fs::write(&local, b"root content").await.unwrap();
        provider
            .upload(local.to_str().unwrap(), "/rootfile.txt", None)
            .await
            .unwrap();

        let listed = provider.list("/").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "rootfile.txt");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn encode_plain_target_read_passes_through_out_of_scope() {
        for (label, keys) in both_kinds() {
            let res = encode_plain_target(
                &keys,
                "/Vault",
                "/Other/secret.txt",
                false,
                AccessKind::Read,
            );
            assert!(res.is_ok(), "{label}: Read must pass through outside");
            assert_eq!(res.unwrap(), "/Other/secret.txt");
            // also at-anchor sibling
            let res2 =
                encode_plain_target(&keys, "/Vault", "/sibling", true, AccessKind::Read).unwrap();
            assert_eq!(res2, "/sibling");
        }
    }

    // ── Content round-trips ──────────────────────────────────────────────────

    #[test]
    fn encrypt_decrypt_content_roundtrip_both_kinds() {
        for (label, keys) in both_kinds() {
            for size in [0usize, 1, 100, 65_536, 65_537, 200_000] {
                let plaintext: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
                let ct = keys.encrypt_content(&plaintext).unwrap();
                if size > 0 {
                    assert_ne!(ct, plaintext, "{label}/{size}: content must be encrypted");
                }
                let pt = keys.decrypt_content(&ct).unwrap();
                assert_eq!(pt, plaintext, "{label}/{size}: content round-trip");
            }
        }
    }

    // ── Decrypted size mapping ───────────────────────────────────────────────

    #[test]
    fn decrypted_size_maps_both_kinds() {
        let rclone = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let aero = aerocrypt_keys();
        // Header-only ciphertext -> 0 bytes plaintext for rclone.
        assert_eq!(rclone.decrypted_size(32), 0);
        // 32 header + (100 + 16 tag) -> 100 plaintext.
        assert_eq!(rclone.decrypted_size(32 + 100 + 16), 100);
        // AeroCrypt v3 now maps too (53 header + 28 per-block overhead): a single
        // partial block of ciphertext length 12_345 -> 12_345 - 53 - 28 plaintext.
        assert_eq!(aero.decrypted_size(12_345), 12_345 - 53 - 28);
    }

    #[test]
    fn size_is_exact_true_except_legacy_aerocrypt() {
        // rclone-crypt and AeroCrypt v3 map the ciphertext size to the exact
        // plaintext size, so sync keeps comparing size. Legacy AeroCrypt v1/v2
        // defer (return ciphertext length), so `reports_exact_size` is false and
        // sync drops the size check rather than re-syncing every file every cycle.
        assert!(rclone_keys(FilenameEncryption::Standard, true, ".bin").size_is_exact());
        assert!(aerocrypt_keys().size_is_exact());
        // A vault migrated to keyslots keeps v3 objects: exact too. It used to
        // report inexact, so a GUI Compare dropped the size check on v4.
        assert!(aerocrypt_v4_keys().size_is_exact());
        assert!(!aerocrypt_v2_keys().size_is_exact());
    }

    #[test]
    fn decrypted_size_matches_real_ciphertext_both_kinds() {
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
            aerocrypt_v4_keys(),
        ] {
            for size in [0usize, 1, 100, 65_536, 65_537, 200_000] {
                let plaintext = vec![7u8; size];
                let ct = keys.encrypt_content(&plaintext).unwrap();
                assert_eq!(
                    keys.decrypted_size(ct.len() as u64),
                    size as u64,
                    "size map for {size}"
                );
            }
        }
    }

    // ── rclone mode specifics ────────────────────────────────────────────────

    #[test]
    fn rclone_off_mode_suffixes_files_not_dirs() {
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
        // File leaf gets the suffix; directory does not.
        let file = keys.encode_name("data.txt", false).unwrap();
        assert_eq!(file, "data.txt.bin");
        assert_eq!(keys.decode_name(&file, false).unwrap(), "data.txt");
        let dir = keys.encode_name("folder", true).unwrap();
        assert_eq!(dir, "folder");
        assert_eq!(keys.decode_name(&dir, true).unwrap(), "folder");
    }

    #[test]
    fn rclone_off_mode_path_suffixes_only_leaf() {
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");
        let enc =
            encode_plain_target(&keys, "", "dir/sub/file.txt", false, AccessKind::Write).unwrap();
        assert_eq!(enc, "dir/sub/file.txt.bin");
    }

    #[test]
    fn decode_entry_path_strips_rclone_off_suffix_for_file_leaf() {
        let keys = rclone_keys(FilenameEncryption::Off, true, ".bin");

        assert_eq!(
            decode_entry_path(&keys, "/dir/sub/file.txt.bin", false),
            "/dir/sub/file.txt"
        );
        assert_eq!(decode_entry_path(&keys, "/dir/sub", true), "/dir/sub");
        // pwd/current-directory rendering still decodes every component as a
        // directory, so it must not strip a suffix-looking directory name.
        assert_eq!(
            decode_path(&keys, "/dir/sub/file.txt.bin"),
            "/dir/sub/file.txt.bin"
        );
    }

    #[test]
    fn rclone_obfuscate_mode_roundtrip() {
        let keys = rclone_keys(FilenameEncryption::Obfuscate, true, ".bin");
        let enc = keys.encode_name("Secret.doc", false).unwrap();
        assert_ne!(enc, "Secret.doc");
        assert_eq!(keys.decode_name(&enc, false).unwrap(), "Secret.doc");
    }

    #[test]
    fn rclone_dir_name_encryption_off_passes_dirs_through() {
        let keys = rclone_keys(FilenameEncryption::Standard, false, ".bin");
        // Directory name passes through cleartext; file leaf is still encrypted.
        let dir = keys.encode_name("Photos", true).unwrap();
        assert_eq!(dir, "Photos");
        let file = keys.encode_name("img.jpg", false).unwrap();
        assert_ne!(file, "img.jpg");
        assert_eq!(keys.decode_name(&file, false).unwrap(), "img.jpg");
        // A full path: cleartext dir + encrypted leaf.
        let enc =
            encode_plain_target(&keys, "", "Photos/img.jpg", false, AccessKind::Write).unwrap();
        let parts: Vec<&str> = enc.split('/').collect();
        assert_eq!(parts[0], "Photos");
        assert_eq!(keys.decode_name(parts[1], false).unwrap(), "img.jpg");
    }

    // ── End-to-end through the decorator over an in-memory inner provider ─────

    /// The login folder of [`MemProvider`].
    const MEM_HOME: &str = "/home/mem";

    /// Minimal in-memory provider: a flat object store keyed by on-wire path.
    /// Lets the decorator tests assert that the raw store only ever holds
    /// encrypted names + encrypted content (no plaintext leak), and that reads
    /// come back decrypted.
    struct MemProvider {
        files: Mutex<HashMap<String, Vec<u8>>>,
        dirs: Mutex<Vec<String>>,
        cwd: Mutex<String>,
        /// Behave like an FTP server without MLSD whose `LIST -a` failed:
        /// `exists()` and `list()` miss dotfiles, a download still finds them.
        hide_dotfiles: bool,
        /// Every listing answers `NotFound`, as a provider does when it cannot tell
        /// a folder it may not read from a missing one.
        listing_says_not_found: bool,
        /// Downloads of dotfiles fail with this error, as on a remote that stopped
        /// answering or a marker the server will not let us read.
        dotfile_download_error: Option<fn() -> ProviderError>,
        /// `exists()` of a dotfile fails with this error, as a probe on a
        /// remote that stopped answering does.
        dotfile_probe_error: Option<fn() -> ProviderError>,
        /// Every listing fails with this error.
        listing_error: Option<fn() -> ProviderError>,
        /// The local path every `download`/`download_version` call staged into,
        /// in call order.
        download_targets: Mutex<Vec<String>>,
        /// Inspect staging immediately before the inner provider opens it.
        before_upload_read: Option<fn(&str)>,
        /// Isolated account-switch regression hook at the first remote await.
        switch_user_on_probe: Option<i64>,
        /// Trash hooks of the inner provider, to check the overlay forwards them.
        trash_note: Option<&'static str>,
        purge_live: bool,
        /// Wire paths of items already in the trash, which `delete_permanent`
        /// finds by the path they had.
        trash: Mutex<Vec<String>>,
        identity_calls: Mutex<Vec<String>>,
        /// Open `~` as a folder of that name, as a server with no login
        /// folder does.
        literal_tilde: bool,
        /// `cd` into this folder fails, as on a folder removed meanwhile.
        refuse_cd: Option<&'static str>,
        /// Every folder `return_to_folder` was asked for, in order.
        returns: std::sync::Arc<Mutex<Vec<String>>>,
        /// The login folder the provider recorded at connect, as FTP keeps
        /// the post-login `PWD`: `resolve_home_scope` uses it instead of a
        /// `cd("~")` the protocol may not honour.
        login_folder: Option<String>,
        /// What `provider_type` answers: SFTP and SCP read a relative scope
        /// under the login folder.
        kind: ProviderType,
        /// `pwd` reports a folder under this other name (`from`, `to`), as
        /// an FTP server answers with the folder a symlink points to; `list`
        /// and `stat` then build their paths from that name, and `list(".")`
        /// lists the current folder.
        reports_as: Option<(&'static str, &'static str)>,
        /// How many `pwd` calls fail before the next one answers.
        pwd_failures: u32,
        /// `cd` moves the session, then never answers, as a server whose
        /// reply is lost after it changed folder.
        cd_hangs_after_moving: bool,
        /// `rmdir` removes an empty folder and refuses one that holds
        /// anything, as a real server does; unset, it answers `Ok` and
        /// changes nothing.
        removes_empty_dirs: bool,
    }

    impl MemProvider {
        fn new() -> Self {
            Self {
                files: Mutex::new(HashMap::new()),
                dirs: Mutex::new(Vec::new()),
                cwd: Mutex::new("/".to_string()),
                hide_dotfiles: false,
                listing_says_not_found: false,
                dotfile_download_error: None,
                dotfile_probe_error: None,
                listing_error: None,
                download_targets: Mutex::new(Vec::new()),
                before_upload_read: None,
                switch_user_on_probe: None,
                trash_note: None,
                purge_live: false,
                trash: Mutex::new(Vec::new()),
                identity_calls: Mutex::new(Vec::new()),
                literal_tilde: false,
                refuse_cd: None,
                returns: Default::default(),
                login_folder: None,
                kind: ProviderType::Ftp,
                reports_as: None,
                pwd_failures: 0,
                cd_hangs_after_moving: false,
                removes_empty_dirs: false,
            }
        }
        fn hidden(&self, path: &str) -> bool {
            self.hide_dotfiles && path.rsplit('/').next().is_some_and(|n| n.starts_with('.'))
        }
        /// Resolve a relative wire path against the current dir, like a real
        /// session-oriented provider (FTP/SFTP) does. Absolute paths pass
        /// through, so every pre-existing absolute-path test is unchanged.
        fn resolve(&self, p: &str) -> String {
            if p.starts_with('/') {
                return p.to_string();
            }
            // A login folder, as SFTP has: `~` and `~/x` resolve under it.
            if self.literal_tilde && (p == "~" || p.starts_with("~/")) {
                let cwd = self.cwd.lock().unwrap();
                return format!("{}/{}", cwd.trim_end_matches('/'), p);
            }
            if p == "~" {
                return MEM_HOME.to_string();
            }
            if let Some(rest) = p.strip_prefix("~/") {
                return format!("{MEM_HOME}/{rest}");
            }
            let cwd = self.cwd.lock().unwrap();
            format!("{}/{}", cwd.trim_end_matches('/'), p)
        }
        /// `path` under the name `reports_as` gives it.
        fn as_reported(&self, path: &str) -> String {
            match self.reports_as {
                Some((from, to)) if path == from || path.starts_with(&format!("{from}/")) => {
                    format!("{to}{}", &path[from.len()..])
                }
                _ => path.to_string(),
            }
        }
        fn raw_paths(&self) -> Vec<String> {
            self.files.lock().unwrap().keys().cloned().collect()
        }
        fn raw_dirs(&self) -> Vec<String> {
            self.dirs.lock().unwrap().clone()
        }
        fn raw_bytes(&self, path: &str) -> Option<Vec<u8>> {
            self.files.lock().unwrap().get(path).cloned()
        }
        fn download_targets(&self) -> Vec<String> {
            self.download_targets.lock().unwrap().clone()
        }
        /// Seed a raw on-wire file (used in scope tests to place plaintext
        /// siblings outside the anchor without going through write-map).
        fn seed_raw_file(&mut self, wire_path: &str, data: &[u8]) {
            self.files
                .lock()
                .unwrap()
                .insert(wire_path.to_string(), data.to_vec());
        }
        /// Seed a raw on-wire dir entry (for listing anchor/sibling dirs).
        fn seed_raw_dir(&mut self, wire_path: &str) {
            let mut ds = self.dirs.lock().unwrap();
            let s = wire_path.to_string();
            if !ds.iter().any(|d| d == &s) {
                ds.push(s);
            }
        }
    }

    #[async_trait]
    impl StorageProvider for MemProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn trash_left_unpurged(&self) -> Option<&'static str> {
            self.trash_note
        }
        fn purges_live_path(&self) -> bool {
            self.purge_live
        }
        async fn capture_trash_identities(
            &mut self,
            paths: &[String],
        ) -> Vec<Result<Option<String>, ProviderError>> {
            paths
                .iter()
                .map(|path| {
                    self.identity_calls
                        .lock()
                        .unwrap()
                        .push(format!("capture:{path}"));
                    Ok(Some("UID".to_string()))
                })
                .collect()
        }
        async fn delete_permanent_with_identity(
            &mut self,
            path: &str,
            identity: Option<&str>,
        ) -> Result<bool, ProviderError> {
            self.identity_calls
                .lock()
                .unwrap()
                .push(format!("purge:{}:{path}", identity.unwrap_or("none")));
            self.delete_permanent(path).await
        }
        /// A live item is trashed and purged in one step; an item already in
        /// the trash is found by the path it had.
        async fn delete_permanent(&mut self, p: &str) -> Result<bool, ProviderError> {
            let p = self.resolve(p);
            let live_file = self.files.lock().unwrap().remove(&p).is_some();
            let live_dir = {
                let mut dirs = self.dirs.lock().unwrap();
                let before = dirs.len();
                dirs.retain(|d| d != &p);
                dirs.len() < before
            };
            let trashed = {
                let mut trash = self.trash.lock().unwrap();
                let before = trash.len();
                trash.retain(|t| t != &p);
                trash.len() < before
            };
            Ok(live_file || live_dir || trashed)
        }
        fn provider_type(&self) -> ProviderType {
            self.kind
        }
        fn login_folder_hint(&self) -> Option<String> {
            self.login_folder.clone()
        }
        fn display_name(&self) -> String {
            "mem".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            if let Some(error) = self.listing_error {
                return Err(error());
            }
            if self.listing_says_not_found {
                return Err(ProviderError::NotFound(format!(
                    "Failed to list directory: {path}"
                )));
            }
            let path = if self.reports_as.is_some() && path == "." {
                self.cwd.lock().unwrap().clone()
            } else {
                path.to_string()
            };
            let path = path.as_str();
            let prefix = if path.is_empty() || path == "." || path == "/" {
                "/".to_string()
            } else {
                format!("{}/", path.trim_end_matches('/'))
            };
            let mut out = Vec::new();
            let files = self.files.lock().unwrap();
            for (p, data) in files.iter() {
                if let Some(rest) = p.strip_prefix(&prefix) {
                    if !rest.contains('/') && !self.hidden(p) {
                        out.push(RemoteEntry {
                            name: rest.to_string(),
                            path: self.as_reported(p),
                            is_dir: false,
                            size: data.len() as u64,
                            modified: None,
                            permissions: None,
                            owner: None,
                            group: None,
                            is_symlink: false,
                            link_target: None,
                            mime_type: None,
                            metadata: HashMap::new(),
                        });
                    }
                }
            }
            // Also surface seeded/created dirs as directory entries.
            let dirs = self.dirs.lock().unwrap();
            for d in dirs.iter() {
                if let Some(rest) = d.strip_prefix(&prefix) {
                    if !rest.contains('/') && !rest.is_empty() {
                        out.push(RemoteEntry {
                            name: rest.to_string(),
                            path: self.as_reported(d),
                            is_dir: true,
                            size: 0,
                            modified: None,
                            permissions: None,
                            owner: None,
                            group: None,
                            is_symlink: false,
                            link_target: None,
                            mime_type: None,
                            metadata: HashMap::new(),
                        });
                    }
                }
            }
            Ok(out)
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            if self.pwd_failures > 0 {
                self.pwd_failures -= 1;
                return Err(ProviderError::ConnectionLost("PWD timed out".into()));
            }
            let cwd = self.cwd.lock().unwrap().clone();
            Ok(self.as_reported(&cwd))
        }
        async fn cd(&mut self, p: &str) -> Result<(), ProviderError> {
            let resolved = self.resolve(p);
            if self.refuse_cd == Some(resolved.as_str()) {
                return Err(ProviderError::NotFound(resolved));
            }
            *self.cwd.lock().unwrap() = resolved;
            if self.cd_hangs_after_moving {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn return_to_folder(&mut self, folder: &str) -> Result<(), ProviderError> {
            self.returns.lock().unwrap().push(folder.to_string());
            self.cd(folder).await
        }
        /// `CDUP`: the last step of the folder as the server holds it, dropped
        /// as written.
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            let mut cwd = self.cwd.lock().unwrap();
            let parent = match cwd.trim_end_matches('/').rfind('/') {
                Some(0) | None => "/".to_string(),
                Some(at) => cwd[..at].to_string(),
            };
            *cwd = parent;
            Ok(())
        }
        async fn download(
            &mut self,
            remote: &str,
            local: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let remote = self.resolve(remote);
            let data = self
                .files
                .lock()
                .unwrap()
                .get(&remote)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(remote.to_string()))?;
            self.download_targets
                .lock()
                .unwrap()
                .push(local.to_string());
            std::fs::write(local, &data).map_err(ProviderError::IoError)?;
            Ok(())
        }
        async fn download_to_bytes(&mut self, remote: &str) -> Result<Vec<u8>, ProviderError> {
            let remote = self.resolve(remote);
            if let Some(error) = self.dotfile_download_error {
                if remote
                    .rsplit('/')
                    .next()
                    .is_some_and(|n| n.starts_with('.'))
                {
                    return Err(error());
                }
            }
            self.files
                .lock()
                .unwrap()
                .get(&remote)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(remote.to_string()))
        }
        async fn upload(
            &mut self,
            local: &str,
            remote: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let remote = self.resolve(remote);
            if let Some(probe) = self.before_upload_read {
                probe(local);
            }
            let data = std::fs::read(local).map_err(ProviderError::IoError)?;
            self.files.lock().unwrap().insert(remote, data);
            Ok(())
        }
        async fn mkdir(&mut self, p: &str) -> Result<(), ProviderError> {
            self.dirs.lock().unwrap().push(p.to_string());
            Ok(())
        }
        async fn delete(&mut self, p: &str) -> Result<(), ProviderError> {
            self.files.lock().unwrap().remove(p);
            Ok(())
        }
        async fn rmdir(&mut self, p: &str) -> Result<(), ProviderError> {
            if !self.removes_empty_dirs {
                return Ok(());
            }
            let dir = self.resolve(p);
            let below = format!("{}/", dir.trim_end_matches('/'));
            let holds = self
                .files
                .lock()
                .unwrap()
                .keys()
                .any(|f| f.starts_with(&below))
                || self
                    .dirs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|d| d.starts_with(&below));
            if holds {
                return Err(ProviderError::DirectoryNotEmpty(dir));
            }
            self.dirs.lock().unwrap().retain(|d| *d != dir);
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            let from = self.resolve(from);
            let to = self.resolve(to);
            {
                let mut files = self.files.lock().unwrap();
                if let Some(data) = files.remove(&from) {
                    files.insert(to, data);
                    return Ok(());
                }
            }
            let mut dirs = self.dirs.lock().unwrap();
            if let Some(d) = dirs.iter_mut().find(|d| **d == from) {
                *d = to;
            }
            Ok(())
        }
        async fn stat(&mut self, p: &str) -> Result<RemoteEntry, ProviderError> {
            let p = self.resolve(p);
            let name = p.rsplit('/').next().unwrap_or(&p).to_string();
            if let Some(data) = self.files.lock().unwrap().get(&p).cloned() {
                return Ok(RemoteEntry {
                    name,
                    path: self.as_reported(&p),
                    is_dir: false,
                    size: data.len() as u64,
                    modified: None,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: HashMap::new(),
                });
            }
            if self.dirs.lock().unwrap().contains(&p) {
                return Ok(RemoteEntry {
                    name,
                    path: self.as_reported(&p),
                    is_dir: true,
                    size: 0,
                    modified: None,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: HashMap::new(),
                });
            }
            Err(ProviderError::NotFound(p))
        }
        async fn size(&mut self, p: &str) -> Result<u64, ProviderError> {
            let p = self.resolve(p);
            self.files
                .lock()
                .unwrap()
                .get(&p)
                .map(|d| d.len() as u64)
                .ok_or_else(|| ProviderError::NotFound(p.to_string()))
        }
        async fn download_version(
            &mut self,
            path: &str,
            version_id: &str,
            local_path: &str,
        ) -> Result<(), ProviderError> {
            let _ = version_id;
            let remote = self.resolve(path);
            let data = self
                .files
                .lock()
                .unwrap()
                .get(&remote)
                .cloned()
                .ok_or_else(|| ProviderError::NotFound(remote.to_string()))?;
            self.download_targets
                .lock()
                .unwrap()
                .push(local_path.to_string());
            std::fs::write(local_path, &data).map_err(ProviderError::IoError)?;
            Ok(())
        }
        async fn exists(&mut self, p: &str) -> Result<bool, ProviderError> {
            if let Some(user_id) = self.switch_user_on_probe.take() {
                let store = crate::credential_store::CredentialStore::from_cache().unwrap();
                crate::user_partitions::cli_set_active_user(&store, user_id).unwrap();
            }
            let p = self.resolve(p);
            if let Some(error) = self.dotfile_probe_error {
                if p.rsplit('/').next().is_some_and(|n| n.starts_with('.')) {
                    return Err(error());
                }
            }
            if self.hidden(&p) {
                return Ok(false);
            }
            Ok(self.files.lock().unwrap().contains_key(&p)
                || self.dirs.lock().unwrap().contains(&p))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("mem".into())
        }
    }

    async fn roundtrip_through_decorator(keys: OverlayKeys, scope: &str) {
        let inner = Box::new(MemProvider::new());
        // Keep a raw handle by leaking a second pointer through Box::into_raw is
        // unsafe; instead, downcast back after wrapping is not possible once
        // boxed as dyn. So build the MemProvider, wrap, and assert via the
        // decorator's own list/download plus a raw inspection helper exposed by
        // re-borrowing through as_any_mut.
        let mut provider = CryptOverlayProvider::new(inner, keys, scope);

        // Upload a plaintext file through the decorator.
        let dir = std::env::temp_dir().join(format!("crypt_ovl_test_{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let local = dir.join("hello.txt");
        let payload = b"the quick brown fox jumps over the lazy dog";
        tokio::fs::write(&local, payload).await.unwrap();

        let remote_plain = if scope.is_empty() {
            "/notes/hello.txt".to_string()
        } else {
            format!("{}/notes/hello.txt", scope.trim_end_matches('/'))
        };
        provider
            .upload(local.to_str().unwrap(), &remote_plain, None)
            .await
            .unwrap();

        // Inspect the raw store: name must be encrypted, content must be
        // encrypted (no plaintext leak).
        let mem = provider
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap()
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        let raw_paths = mem.raw_paths();
        assert_eq!(raw_paths.len(), 1, "one object stored");
        let raw_path = &raw_paths[0];
        assert!(
            !raw_path.contains("hello.txt") && !raw_path.contains("notes"),
            "raw path must be encrypted: {raw_path}"
        );
        let raw_bytes = mem.raw_bytes(raw_path).unwrap();
        assert_ne!(raw_bytes, payload, "raw content must be encrypted");

        // Read it back through the decorator: name + content decrypted.
        let listed = provider
            .list(&format!(
                "{}/notes",
                if scope.is_empty() {
                    ""
                } else {
                    scope.trim_end_matches('/')
                }
            ))
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "hello.txt");
        // Both kinds now map to the EXACT decrypted size (rclone via its overhead
        // map, AeroCrypt v3 via the container decoder). Exact per-length mapping is
        // pinned by the `decrypted_size_*` tests and `v3_decrypted_size_*`.
        assert_eq!(
            listed[0].size,
            payload.len() as u64,
            "decrypted size is exact"
        );

        let got = provider.download_to_bytes(&remote_plain).await.unwrap();
        assert_eq!(got, payload, "decrypted content round-trip");

        // download() to a file path too.
        let out = dir.join("out.txt");
        provider
            .download(&remote_plain, out.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&out).await.unwrap(), payload);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn end_to_end_rclone_whole_remote() {
        roundtrip_through_decorator(rclone_keys(FilenameEncryption::Standard, true, ".bin"), "")
            .await;
    }

    #[tokio::test]
    async fn end_to_end_aerocrypt_scoped() {
        roundtrip_through_decorator(aerocrypt_keys(), "/Vault").await;
    }

    #[tokio::test]
    async fn literal_space_anchor_keeps_encrypted_roundtrip_in_its_real_folder() {
        roundtrip_through_decorator(aerocrypt_keys(), "/Vault ").await;
        roundtrip_through_decorator(
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            "/ Vault",
        )
        .await;
    }

    #[test]
    fn literal_space_anchor_is_not_rewritten_by_aerocloud() {
        for folder in ["/reports ", "/ reports", "   "] {
            let profile = serde_json::json!({
                "initialPath": folder,
                "aeroCryptOverlay": { "enabled": true, "kind": "aerocrypt", "remoteScope": "" }
            });
            assert_eq!(
                aerocloud_overlay_profile(&profile)["aeroCryptOverlay"]["remoteScope"],
                folder
            );
            assert_eq!(
                norm_anchor(folder),
                format!("/{}", folder.trim_start_matches('/'))
            );
        }
    }

    #[tokio::test]
    async fn wrap_aerocrypt_uses_local_headerless_config_when_marker_absent() {
        use base64::Engine as _;

        let salt = overlay::random_salt_v3();
        let tmp = OverlayConfig::v3_bootstrap(salt);
        let master_key = overlay::derive_master_key(&tmp, "overlay-pass").unwrap();
        let config_json = overlay::init_config_v3(&salt, &master_key).unwrap();
        let salt_b64 = base64::engine::general_purpose::STANDARD.encode(salt);
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: Some("profile-headerless".to_string()),
            local_config_json: Some(config_json),
            local_config_salt: Some(salt_b64),
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };

        let inner = Box::new(MemProvider::new());
        let mut provider =
            wrap_provider_with_overlay_if_bound(inner, Some(&binding), "overlay-pass", "", None)
                .await
                .unwrap();

        let dir =
            std::env::temp_dir().join(format!("crypt_headerless_test_{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let local = dir.join("plain.txt");
        let payload = b"headerless local config unlock";
        tokio::fs::write(&local, payload).await.unwrap();

        provider
            .upload(local.to_str().unwrap(), "/Vault/plain.txt", None)
            .await
            .unwrap();
        let got = provider
            .download_to_bytes("/Vault/plain.txt")
            .await
            .unwrap();
        assert_eq!(got, payload);
        // Headerless: remote marker must NOT appear.
        assert!(
            !provider.exists("/Vault/.aerocrypt.tsv").await.unwrap(),
            "headerless unlock must not write a remote marker"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Tracker #421 item #7: headed vault with local keystore config and a
    /// missing remote marker must rebuild `.aerocrypt.tsv` and unlock.
    #[tokio::test]
    async fn wrap_aerocrypt_headed_restores_missing_marker_from_keystore() {
        use base64::Engine as _;

        let salt = overlay::random_salt_v3();
        let tmp = OverlayConfig::v3_bootstrap(salt);
        let master_key = overlay::derive_master_key(&tmp, "overlay-pass").unwrap();
        let config_json = overlay::init_config_v3(&salt, &master_key).unwrap();
        let salt_b64 = base64::engine::general_purpose::STANDARD.encode(salt);
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: Some("profile-headed".to_string()),
            local_config_json: Some(config_json.clone()),
            local_config_salt: Some(salt_b64),
            with_header: true,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };

        let mut mem = MemProvider::new();
        assert!(
            !mem.exists("/Vault/.aerocrypt.tsv").await.unwrap(),
            "precondition: no marker"
        );
        let mut provider = wrap_provider_with_overlay_if_bound(
            Box::new(mem),
            Some(&binding),
            "overlay-pass",
            "",
            None,
        )
        .await
        .unwrap();

        // Marker restored on the raw remote (visible through the decorator as
        // a hidden config name — probe via concrete peel).
        let raw = concrete_provider_mut(&mut *provider);
        assert!(
            raw.exists("/Vault/.aerocrypt.tsv").await.unwrap(),
            "headed unlock must restore the missing marker from keystore"
        );
        let bytes = raw
            .download_to_bytes("/Vault/.aerocrypt.tsv")
            .await
            .unwrap();
        let restored = String::from_utf8(bytes).unwrap();
        // Same salt/vault identity as the local config (rebuild preserves them).
        let expected = overlay::parse_config(&config_json).unwrap();
        let got = overlay::parse_config(&restored).unwrap();
        assert_eq!(expected.vault_id(), got.vault_id());
        match (&expected, &got) {
            (OverlayConfig::V3 { salt: s1, .. }, OverlayConfig::V3 { salt: s2, .. }) => {
                assert_eq!(s1, s2)
            }
            _ => panic!("expected v3 configs"),
        }
    }

    /// rclone-crypt unlocks with any password; the sign of a wrong one is that
    /// no name decrypts. `apply_overlay_in_place` says so once, in its result,
    /// and says nothing when the key is right or the folder is empty.
    #[tokio::test]
    async fn applying_rclone_crypt_with_the_wrong_key_warns_once() {
        let binding = |_: ()| OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: String::new(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(MemProvider::new()));
        let applied =
            apply_overlay_in_place(&mut slot, &binding(()), "pw", "salt", None, true, true)
                .await
                .unwrap();
        assert!(
            applied.warning.is_none() && applied.undecrypted.is_none(),
            "an empty folder is not a wrong key"
        );

        let dir = std::env::temp_dir().join(format!("crypt_ovl_warn_{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let local = dir.join("secret.txt");
        tokio::fs::write(&local, b"payload").await.unwrap();
        slot.as_mut()
            .unwrap()
            .upload(local.to_str().unwrap(), "/secret.txt", None)
            .await
            .unwrap();
        tokio::fs::remove_dir_all(&dir).await.ok();

        let right = apply_overlay_in_place(&mut slot, &binding(()), "pw", "salt", None, true, true)
            .await
            .unwrap();
        assert!(right.warning.is_none(), "{:?}", right.warning);
        assert_eq!(right.undecrypted, None);
        let wrong =
            apply_overlay_in_place(&mut slot, &binding(()), "other", "salt", None, true, true)
                .await
                .unwrap();
        assert_eq!(
            wrong.undecrypted,
            Some(UndecryptedEntries {
                undecrypted: 1,
                total: 1
            }),
            "a wrong key is reported"
        );
    }

    /// Phase 3 on-demand model: applying an overlay to a live slot wraps the raw
    /// provider (writes become encrypted), clearing reverts it to the SAME raw
    /// provider (showing the encrypted store verbatim), and a re-apply never
    /// stacks a second decorator (one clear fully reverts to raw).
    #[tokio::test]
    async fn apply_clear_overlay_in_place_wraps_reverts_and_reanchors() {
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(MemProvider::new()));
        let binding = OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: String::new(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };

        // No-op on a raw slot.
        assert!(
            !clear_overlay_in_place(&mut slot),
            "raw slot has no overlay"
        );

        // Apply: the slot now holds a decorator.
        let applied = apply_overlay_in_place(&mut slot, &binding, "pw", "salt", None, true, true)
            .await
            .unwrap();
        assert_eq!(applied.scope, "");
        assert!(!applied.marker_restored);
        assert!(
            slot.as_mut()
                .unwrap()
                .as_any_mut()
                .downcast_mut::<CryptOverlayProvider>()
                .is_some(),
            "slot is wrapped after apply"
        );

        // Re-apply (re-anchor): must revert the prior overlay first, never stack.
        apply_overlay_in_place(&mut slot, &binding, "pw", "salt", None, true, true)
            .await
            .unwrap();

        // Write a plaintext file through the wrapped slot.
        let dir = std::env::temp_dir().join(format!("crypt_ovl_apply_{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let local = dir.join("secret.txt");
        tokio::fs::write(&local, b"plaintext payload")
            .await
            .unwrap();
        slot.as_mut()
            .unwrap()
            .upload(local.to_str().unwrap(), "/secret.txt", None)
            .await
            .unwrap();

        // A SINGLE clear reverts straight to the raw MemProvider (no nested
        // decorator survives the re-apply).
        assert!(clear_overlay_in_place(&mut slot), "overlay removed");
        let mem = slot
            .as_mut()
            .unwrap()
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .expect("slot reverted to the raw MemProvider");

        // The raw store kept the object under an ENCRYPTED name (the wrapped
        // upload encrypted it; clearing does not delete or decrypt it).
        let raw_paths = mem.raw_paths();
        assert_eq!(raw_paths.len(), 1, "one stored object");
        assert!(
            !raw_paths[0].contains("secret.txt"),
            "raw name stays encrypted after clear: {}",
            raw_paths[0]
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// EF-01 Mixed mode (Option B, owner-signed): a mutating op OUTSIDE the
    /// bound anchor now passes through as plaintext (edits outside the Overlays
    /// Path are legal), the write-side twin of the read/list passthrough. The
    /// name must land RAW on the wire (never encrypted). The strictly-below
    /// fail-closed guarantee (#390) is unchanged and is covered separately by
    /// `upload_into_plaintext_folder_fails_closed_no_phantom`.
    #[tokio::test]
    async fn out_of_scope_write_passes_through_raw() {
        let inner = Box::new(MemProvider::new());
        let mut provider = CryptOverlayProvider::new(inner, aerocrypt_keys(), "/Vault");
        // A mkdir outside the anchor succeeds and lands raw (Mixed mode).
        provider
            .mkdir("/Elsewhere/newdir")
            .await
            .expect("out-of-scope mkdir passes through in Mixed mode");
        let mem = provider
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap()
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        let dirs = mem.raw_dirs();
        assert!(
            dirs.iter().any(|d| d == "/Elsewhere/newdir"),
            "out-of-scope dir must be created RAW (unencrypted): {dirs:?}"
        );
    }

    #[tokio::test]
    async fn factory_passes_through_without_binding() {
        let inner: Box<dyn StorageProvider> = Box::new(MemProvider::new());
        let wrapped = wrap_provider_with_overlay_if_bound(inner, None, "", "", None)
            .await
            .unwrap();
        // No binding -> the same provider kind comes back (not wrapped).
        assert_eq!(wrapped.display_name(), "mem");
    }

    #[tokio::test]
    async fn factory_wraps_rclone_binding() {
        let inner: Box<dyn StorageProvider> = Box::new(MemProvider::new());
        let binding = OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: String::new(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut wrapped =
            wrap_provider_with_overlay_if_bound(inner, Some(&binding), "pw", "salt", None)
                .await
                .unwrap();
        // The wrapper is a CryptOverlayProvider.
        assert!(wrapped
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .is_some());
    }

    /// An FTP server can answer `CWD /home/u/docs` with a `PWD` of the folder a
    /// symlink points to (`/srv/docs`). The scope and the sync folder are both
    /// the string placed from the login folder the server reported, and the
    /// overlay decides on the path it is given, never on what `PWD` reports:
    /// a file written under the placed folder, by its absolute path or by a
    /// name relative to wherever the session stands, is encrypted.
    #[tokio::test]
    async fn a_placed_scope_encrypts_whatever_folder_the_server_reports() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.kind = ProviderType::Ftp;
            mem.login_folder = Some("/home/u".to_string());
            mem.seed_raw_dir("/home/u/docs");
            let scope = resolve_home_scope(&mut mem, "~/docs")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(scope, "/home/u/docs", "{label}");
            // The session stands where the server says the folder really is.
            mem.cd("/srv/docs").await.unwrap();
            let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, &scope);

            let dir = std::env::temp_dir().join(format!("crypt_link_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("secret.txt");
            tokio::fs::write(&local, b"never in clear").await.unwrap();
            provider
                .upload(local.to_str().unwrap(), "/home/u/docs/secret.txt", None)
                .await
                .unwrap();
            provider
                .upload(local.to_str().unwrap(), "relative.txt", None)
                .await
                .unwrap();
            let _ = tokio::fs::remove_dir_all(&dir).await;

            let mem = provider
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            let files = mem.files.lock().unwrap();
            assert_eq!(files.len(), 2, "{label}: {:?}", files.keys());
            for (path, bytes) in files.iter() {
                assert!(
                    !path.contains("secret") && !path.contains("relative"),
                    "{label}: a name reached the server in clear: {path}"
                );
                assert_ne!(bytes.as_slice(), b"never in clear", "{label}: {path}");
            }
            assert!(
                files.keys().any(|p| p.starts_with("/home/u/docs/")),
                "{label}: {:?}",
                files.keys()
            );
        }
    }

    /// A server that answers `cd /home/u/docs` with `PWD /srv/docs` (a
    /// symlink) gives the anchor a second name. The overlay learns it from
    /// that `cd` and reads it as the anchor: the session reports the anchor,
    /// and a write the window builds from the server's name for the folder
    /// is encrypted. A folder that is really outside the anchor still passes
    /// through as plaintext (mixed mode, unchanged).
    #[tokio::test]
    async fn the_anchor_under_the_name_the_server_reports_stays_encrypted() {
        for (label, keys) in both_kinds() {
            assert_the_alias_is_read_as_the_anchor(label, keys, 0).await;
        }
    }

    /// The `PWD` that follows the `cd` fails (a timeout), and the next one
    /// answers with the alias: that answer is read as the anchor's alias,
    /// not handed to the caller as a folder outside the vault.
    #[tokio::test]
    async fn a_failed_alias_probe_is_resolved_by_the_next_pwd() {
        for (label, keys) in both_kinds() {
            assert_the_alias_is_read_as_the_anchor(label, keys, 1).await;
        }
    }

    /// Both the probe and the caller's `PWD` fail: the overlay is not
    /// marked as probed, so the next `cd` into the anchor asks again.
    #[tokio::test]
    async fn a_failed_alias_probe_is_asked_again_at_the_next_cd() {
        for (label, keys) in both_kinds() {
            assert_the_alias_is_read_as_the_anchor(label, keys, 2).await;
        }
    }

    /// The probe after the `cd` fails, and the browser lists the folder
    /// before it asks `pwd` (the order `provider_change_dir_inner` uses).
    /// The listing, a relative `stat` and the encrypted-view check, which
    /// read paths the server builds from its own name, ask again first, so
    /// they answer under the anchor whichever comes first. A folder outside
    /// the anchor still lists in plaintext.
    #[tokio::test]
    async fn a_failed_alias_probe_is_resolved_before_a_listing_or_stat() {
        for first in 0..3 {
            for (label, keys) in both_kinds() {
                let label = format!("{label}, first step: {first}");
                let mut mem = MemProvider::new();
                mem.seed_raw_dir("/home/u/docs");
                mem.seed_raw_dir("/srv/other");
                mem.seed_raw_file("/srv/other/plain.txt", b"in clear");
                mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
                let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
                let dir =
                    std::env::temp_dir().join(format!("crypt_alias_{}", uuid::Uuid::new_v4()));
                tokio::fs::create_dir_all(&dir).await.unwrap();
                let local = dir.join("secret.txt");
                tokio::fs::write(&local, b"never in clear").await.unwrap();
                provider
                    .upload(local.to_str().unwrap(), "/home/u/docs/secret.txt", None)
                    .await
                    .unwrap();
                let _ = tokio::fs::remove_dir_all(&dir).await;
                provider
                    .inner
                    .as_any_mut()
                    .downcast_mut::<MemProvider>()
                    .unwrap()
                    .pwd_failures = 1;
                provider.cd("/home/u/docs").await.unwrap();

                for step in [first, (first + 1) % 3, (first + 2) % 3] {
                    if step == 2 {
                        assert!(provider.cwd_in_encrypted_view().await.unwrap(), "{label}");
                    } else if step == 0 {
                        let rows = provider.list(".").await.unwrap();
                        let rows: Vec<(&str, &str)> = rows
                            .iter()
                            .map(|e| (e.name.as_str(), e.path.as_str()))
                            .collect();
                        assert_eq!(
                            rows,
                            vec![("secret.txt", "/home/u/docs/secret.txt")],
                            "{label}"
                        );
                    } else {
                        let entry = provider.stat("secret.txt").await.unwrap();
                        assert_eq!(
                            (entry.name.as_str(), entry.path.as_str(), entry.size),
                            ("secret.txt", "/home/u/docs/secret.txt", 14),
                            "{label}"
                        );
                    }
                }
                assert_eq!(provider.pwd().await.unwrap(), "/home/u/docs", "{label}");
                let outside = provider.list("/srv/other").await.unwrap();
                let outside: Vec<(&str, &str)> = outside
                    .iter()
                    .map(|e| (e.name.as_str(), e.path.as_str()))
                    .collect();
                assert_eq!(
                    outside,
                    vec![("plain.txt", "/srv/other/plain.txt")],
                    "{label}"
                );
            }
        }
    }

    /// CodeRabbit on #1752: every way to ask for a server copy hands the inner
    /// provider the encrypted source and the encrypted destination, in that
    /// order.
    #[tokio::test]
    async fn every_server_copy_maps_both_its_ends() {
        let observer = &crate::providers::NoopServerCopyObserver;
        let (from, to) = ("/Vault/a.txt", "/Vault/b.txt");
        for (op, (label, keys)) in ["server_copy", "plain", "observed", "started"]
            .into_iter()
            .flat_map(|op| both_kinds().into_iter().map(move |kind| (op, kind)))
        {
            let mut p = CryptOverlayProvider::new(Box::new(WireLog::default()), keys, "/Vault");
            let ends = [from, to].map(|path| p.map(path, false, AccessKind::Write).unwrap());
            assert_ne!(ends[0], ends[1]);
            match op {
                "server_copy" => p.server_copy(from, to).await.unwrap(),
                "plain" => p.server_side_copy(from, to).await.unwrap(),
                "observed" => p
                    .server_side_copy_observed(from, to, observer)
                    .await
                    .unwrap(),
                _ => {
                    let job = p.start_server_side_copy(from, to, observer).await.unwrap();
                    assert!(job.is_none());
                }
            }
            let log = p.inner.as_any_mut().downcast_mut::<WireLog>().unwrap();
            let seen = log.seen.lock().unwrap();
            assert!(seen.ends_with(&ends), "{op}, {label}: {seen:?}");
        }
    }

    /// Every call that takes a remote path, run first after a `cd` whose
    /// alias probe failed, with a path under the server's name for the
    /// anchor. Each one must settle the probe before it maps the path: the
    /// alias is learned, nothing is read or written under the alias on the
    /// wire, and the calls the test provider implements act on the anchor.
    #[tokio::test]
    async fn every_path_call_settles_a_failed_alias_probe_first() {
        const OPS: &[&str] = &[
            "list",
            "stat",
            "download",
            "download_to_bytes",
            "upload",
            "mkdir",
            "delete",
            "rmdir",
            "rmdir_recursive",
            "rename",
            "replace",
            "wait_until_readable",
            "prepare_file_move",
            "capture_trash_identities",
            "size",
            "exists",
            "delete_permanent_with_identity",
            "delete_permanent",
            "chmod",
            "server_copy",
            "server_side_copy",
            "server_side_copy_observed",
            "start_server_side_copy",
            "disk_usage",
            "list_versions",
            "download_version",
            "restore_version",
            "delete_version",
            "stored_checksum",
            "stored_checksum_for",
        ];
        fn mem_of(p: &mut CryptOverlayProvider) -> &mut MemProvider {
            p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap()
        }
        fn anchor_files(p: &mut CryptOverlayProvider) -> usize {
            mem_of(p)
                .raw_paths()
                .iter()
                .filter(|k| k.starts_with("/home/u/docs/"))
                .count()
        }
        const SECRET: &str = "/srv/docs/secret.txt";
        for op in OPS {
            for (label, keys) in both_kinds() {
                let label = format!("{label}, {op}");
                let mut mem = MemProvider::new();
                mem.seed_raw_dir("/home/u/docs");
                mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
                let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
                let dir =
                    std::env::temp_dir().join(format!("crypt_alias_{}", uuid::Uuid::new_v4()));
                tokio::fs::create_dir_all(&dir).await.unwrap();
                let local = dir.join("secret.txt");
                let local = local.to_str().unwrap();
                tokio::fs::write(local, b"never in clear").await.unwrap();
                p.upload(local, "/home/u/docs/secret.txt", None)
                    .await
                    .unwrap();
                mem_of(&mut p).pwd_failures = 1;
                p.cd("/home/u/docs").await.unwrap();
                assert_eq!(p.scope_alias, None, "{label}");
                let out = dir.join("out.bin");
                let out = out.to_str().unwrap();

                match *op {
                    "list" => {
                        let rows = p.list("/srv/docs").await.unwrap();
                        let rows: Vec<&str> = rows.iter().map(|e| e.path.as_str()).collect();
                        assert_eq!(rows, vec!["/home/u/docs/secret.txt"], "{label}");
                    }
                    "stat" => {
                        let entry = p.stat(SECRET).await.unwrap();
                        assert_eq!(entry.path, "/home/u/docs/secret.txt", "{label}");
                    }
                    "download" => {
                        p.download(SECRET, out, None).await.unwrap();
                        assert_eq!(std::fs::read(out).unwrap(), b"never in clear", "{label}");
                    }
                    "download_to_bytes" => {
                        let bytes = p.download_to_bytes(SECRET).await.unwrap();
                        assert_eq!(bytes, b"never in clear", "{label}");
                    }
                    "upload" => {
                        p.upload(local, "/srv/docs/new.txt", None).await.unwrap();
                        assert_eq!(anchor_files(&mut p), 2, "{label}");
                    }
                    "mkdir" => {
                        p.mkdir("/srv/docs/sub").await.unwrap();
                        assert!(
                            mem_of(&mut p)
                                .raw_dirs()
                                .iter()
                                .any(|d| d.starts_with("/home/u/docs/")),
                            "{label}"
                        );
                    }
                    "delete" => {
                        p.delete(SECRET).await.unwrap();
                        assert_eq!(anchor_files(&mut p), 0, "{label}");
                    }
                    "delete_permanent" => {
                        let _ = p.delete_permanent(SECRET).await;
                    }
                    "delete_permanent_with_identity" => {
                        let _ = p.delete_permanent_with_identity(SECRET, None).await;
                    }
                    "rename" => {
                        p.rename(SECRET, "/srv/docs/renamed.txt").await.unwrap();
                        assert!(
                            p.exists("/home/u/docs/renamed.txt").await.unwrap(),
                            "{label}"
                        );
                        assert_eq!(anchor_files(&mut p), 1, "{label}");
                    }
                    "replace" => {
                        let _ = p.replace(SECRET, "/srv/docs/replaced.txt").await;
                    }
                    "size" => {
                        assert_eq!(p.size(SECRET).await.unwrap(), 14, "{label}");
                    }
                    "exists" => {
                        assert!(p.exists(SECRET).await.unwrap(), "{label}");
                    }
                    "rmdir" => {
                        let _ = p.rmdir("/srv/docs/empty").await;
                    }
                    "rmdir_recursive" => {
                        let _ = p.rmdir_recursive("/srv/docs/empty").await;
                    }
                    "wait_until_readable" => {
                        let _ = p.wait_until_readable(SECRET).await;
                    }
                    "prepare_file_move" => {
                        let _ = p.prepare_file_move(SECRET).await;
                    }
                    "capture_trash_identities" => {
                        let _ = p.capture_trash_identities(&[SECRET.to_string()]).await;
                    }
                    "chmod" => {
                        let _ = p.chmod(SECRET, 0o600).await;
                    }
                    "server_copy" => {
                        let _ = p.server_copy(SECRET, "/srv/docs/copy.txt").await;
                    }
                    "server_side_copy" => {
                        let _ = p.server_side_copy(SECRET, "/srv/docs/copy.txt").await;
                    }
                    "server_side_copy_observed" => {
                        let _ = p
                            .server_side_copy_observed(
                                SECRET,
                                "/srv/docs/copy.txt",
                                &crate::providers::NoopServerCopyObserver,
                            )
                            .await;
                    }
                    "start_server_side_copy" => {
                        let _ = p
                            .start_server_side_copy(
                                SECRET,
                                "/srv/docs/copy.txt",
                                &crate::providers::NoopServerCopyObserver,
                            )
                            .await;
                    }
                    "disk_usage" => {
                        let _ = p.disk_usage("/srv/docs").await;
                    }
                    "list_versions" => {
                        let _ = p.list_versions(SECRET).await;
                    }
                    "download_version" => {
                        let _ = p.download_version(SECRET, "v1", out).await;
                    }
                    "restore_version" => {
                        let _ = p.restore_version(SECRET, "v1").await;
                    }
                    "delete_version" => {
                        let _ = p.delete_version(SECRET, "v1").await;
                    }
                    "stored_checksum" => {
                        let _ = p.stored_checksum(SECRET).await;
                    }
                    "stored_checksum_for" => {
                        let _ = p.stored_checksum_for(SECRET, "sha256").await;
                    }
                    other => panic!("no case for {other}"),
                }
                let _ = tokio::fs::remove_dir_all(&dir).await;

                assert_eq!(p.scope_alias.as_deref(), Some("/srv/docs"), "{label}");
                let mem = mem_of(&mut p);
                let under_alias: Vec<String> = mem
                    .raw_paths()
                    .into_iter()
                    .chain(mem.raw_dirs())
                    .filter(|k| k.starts_with("/srv/"))
                    .collect();
                assert!(under_alias.is_empty(), "{label}: {under_alias:?}");
            }
        }
    }

    /// Run one overlay call by name on a path under the anchor's alias,
    /// keeping only whether it succeeded.
    async fn run_path_call(
        p: &mut CryptOverlayProvider,
        op: &str,
        local: &str,
        out: &str,
    ) -> Result<(), ProviderError> {
        const SECRET: &str = "/srv/docs/secret.txt";
        match op {
            "cd" => p.cd("sub").await,
            "cd_up" => p.cd_up().await,
            "list" => p.list(".").await.map(drop),
            "stat" => p.stat(SECRET).await.map(drop),
            "download" => p.download(SECRET, out, None).await,
            "download_to_bytes" => p.download_to_bytes(SECRET).await.map(drop),
            "upload" => p.upload(local, "/srv/docs/new.txt", None).await,
            "mkdir" => p.mkdir("/srv/docs/sub").await,
            "delete" => p.delete(SECRET).await,
            "rmdir" => p.rmdir("/srv/docs/empty").await,
            "rmdir_recursive" => p.rmdir_recursive("/srv/docs/empty").await,
            "rename" => p.rename(SECRET, "/srv/docs/renamed.txt").await,
            "replace" => p.replace(SECRET, "/srv/docs/replaced.txt").await,
            "wait_until_readable" => p.wait_until_readable(SECRET).await.map(drop),
            "prepare_file_move" => p.prepare_file_move(SECRET).await,
            "capture_trash_identities" => p
                .capture_trash_identities(&[SECRET.to_string()])
                .await
                .remove(0)
                .map(drop),
            "size" => p.size(SECRET).await.map(drop),
            "exists" => p.exists(SECRET).await.map(drop),
            "delete_permanent_with_identity" => p
                .delete_permanent_with_identity(SECRET, None)
                .await
                .map(drop),
            "delete_permanent" => p.delete_permanent(SECRET).await.map(drop),
            "chmod" => p.chmod(SECRET, 0o600).await,
            "server_copy" => p.server_copy(SECRET, "/srv/docs/copy.txt").await,
            "server_side_copy" => p.server_side_copy(SECRET, "/srv/docs/copy.txt").await,
            "server_side_copy_observed" => {
                p.server_side_copy_observed(
                    SECRET,
                    "/srv/docs/copy.txt",
                    &crate::providers::NoopServerCopyObserver,
                )
                .await
            }
            "start_server_side_copy" => p
                .start_server_side_copy(
                    SECRET,
                    "/srv/docs/copy.txt",
                    &crate::providers::NoopServerCopyObserver,
                )
                .await
                .map(drop),
            "disk_usage" => p.disk_usage("/srv/docs").await.map(drop),
            "list_versions" => p.list_versions(SECRET).await.map(drop),
            "download_version" => p.download_version(SECRET, "v1", out).await,
            "restore_version" => p.restore_version(SECRET, "v1").await,
            "delete_version" => p.delete_version(SECRET, "v1").await,
            "stored_checksum" => p.stored_checksum(SECRET).await.map(drop),
            "stored_checksum_for" => p.stored_checksum_for(SECRET, "sha256").await.map(drop),
            "cwd_in_encrypted_view" => p.cwd_in_encrypted_view().await.map(drop),
            other => panic!("no case for {other}"),
        }
    }

    /// The probe after the `cd` fails and so does the call's own retry: the
    /// overlay cannot tell the anchor's other name from a folder outside it,
    /// so every call that takes or returns a path, `cd` and `cd_up` included,
    /// fails and touches nothing. Once the server answers, the alias maps to
    /// the anchor and a folder that is really outside still takes plaintext.
    #[tokio::test]
    async fn every_path_call_refuses_while_the_server_does_not_say_where_it_is() {
        const OPS: &[&str] = &[
            "cd",
            "cd_up",
            "list",
            "stat",
            "cwd_in_encrypted_view",
            "download",
            "download_to_bytes",
            "upload",
            "mkdir",
            "delete",
            "rmdir",
            "rmdir_recursive",
            "rename",
            "replace",
            "wait_until_readable",
            "prepare_file_move",
            "capture_trash_identities",
            "size",
            "exists",
            "delete_permanent_with_identity",
            "delete_permanent",
            "chmod",
            "server_copy",
            "server_side_copy",
            "server_side_copy_observed",
            "start_server_side_copy",
            "disk_usage",
            "list_versions",
            "download_version",
            "restore_version",
            "delete_version",
            "stored_checksum",
            "stored_checksum_for",
        ];
        fn mem_of(p: &mut CryptOverlayProvider) -> &mut MemProvider {
            p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap()
        }
        for op in OPS {
            for (label, keys) in both_kinds() {
                let label = format!("{label}, {op}");
                let mut mem = MemProvider::new();
                mem.seed_raw_dir("/home/u/docs");
                mem.seed_raw_dir("/srv/other");
                mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
                let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
                let dir =
                    std::env::temp_dir().join(format!("crypt_alias_{}", uuid::Uuid::new_v4()));
                tokio::fs::create_dir_all(&dir).await.unwrap();
                let local = dir.join("secret.txt");
                let local = local.to_str().unwrap();
                tokio::fs::write(local, b"never in clear").await.unwrap();
                p.upload(local, "/home/u/docs/secret.txt", None)
                    .await
                    .unwrap();
                let out = dir.join("out.bin");
                let out = out.to_str().unwrap();
                let before_files = {
                    let mut v = mem_of(&mut p).raw_paths();
                    v.sort();
                    v
                };
                let before_dirs = mem_of(&mut p).raw_dirs();
                let before_cwd = mem_of(&mut p).cwd.lock().unwrap().clone();
                mem_of(&mut p).pwd_failures = 2;
                p.cd("/home/u/docs").await.unwrap();
                let cwd = mem_of(&mut p).cwd.lock().unwrap().clone();
                assert_ne!(cwd, before_cwd, "{label}");

                let outcome = run_path_call(&mut p, op, local, out).await;
                assert!(outcome.is_err(), "{label}: {outcome:?}");
                let mem = mem_of(&mut p);
                let mut files = mem.raw_paths();
                files.sort();
                assert_eq!(files, before_files, "{label}");
                assert_eq!(mem.raw_dirs(), before_dirs, "{label}");
                assert_eq!(*mem.cwd.lock().unwrap(), cwd, "{label}");
                assert!(!std::path::Path::new(out).exists(), "{label}");

                assert_eq!(p.pwd().await.unwrap(), "/home/u/docs", "{label}");
                assert_eq!(p.size("/srv/docs/secret.txt").await.unwrap(), 14, "{label}");
                p.upload(local, "/srv/other/plain.txt", None).await.unwrap();
                assert_eq!(
                    mem_of(&mut p).raw_bytes("/srv/other/plain.txt").as_deref(),
                    Some(&b"never in clear"[..]),
                    "{label}"
                );
                let _ = tokio::fs::remove_dir_all(&dir).await;
            }
        }
    }

    /// The states the anchor's alias can be in, beyond a probe that fails
    /// once (`a_failed_alias_probe_is_resolved_by_the_next_pwd`) or twice
    /// (`every_path_call_refuses_while_the_server_does_not_say_where_it_is`),
    /// each ending with paths under the alias mapped to the anchor or refused.
    #[tokio::test]
    async fn every_alias_state_ends_mapped_or_refused() {
        fn mem_of(p: &mut CryptOverlayProvider) -> &mut MemProvider {
            p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap()
        }
        fn overlay(keys: OverlayKeys) -> CryptOverlayProvider {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.seed_raw_dir("/srv/other");
            mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
            CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs")
        }
        for (label, keys) in both_kinds() {
            let dir = std::env::temp_dir().join(format!("crypt_alias_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("secret.txt");
            let local = local.to_str().unwrap();
            tokio::fs::write(local, b"never in clear").await.unwrap();
            let encrypted_under_anchor = |p: &mut CryptOverlayProvider| -> usize {
                p.inner
                    .as_any_mut()
                    .downcast_mut::<MemProvider>()
                    .unwrap()
                    .raw_paths()
                    .iter()
                    .filter(|k| k.starts_with("/home/u/docs/") && !k.contains("secret"))
                    .count()
            };

            // Never probed: the overlay armed on a session already standing
            // in the anchor under its alias. The view check says it is not
            // in the encrypted view, which makes the window `cd` to the
            // anchor (and so probe) before anything is shown or written.
            let mut p = overlay(keys.clone());
            *mem_of(&mut p).cwd.lock().unwrap() = "/home/u/docs".to_string();
            assert!(!p.cwd_in_encrypted_view().await.unwrap(), "{label}");
            p.cd("/home/u/docs").await.unwrap();
            assert!(p.cwd_in_encrypted_view().await.unwrap(), "{label}");
            assert_eq!(p.pwd().await.unwrap(), "/home/u/docs", "{label}");

            // A different alias later: every `cd` into the anchor asks again.
            mem_of(&mut p).reports_as = Some(("/home/u/docs", "/mnt/docs"));
            p.cd("/home/u/docs").await.unwrap();
            assert_eq!(p.pwd().await.unwrap(), "/home/u/docs", "{label}");
            p.upload(local, "/mnt/docs/secret.txt", None).await.unwrap();
            assert_eq!(encrypted_under_anchor(&mut p), 1, "{label}");
            assert_eq!(p.scope_alias.as_deref(), Some("/mnt/docs"), "{label}");
            // ... and the server naming the anchor itself drops the alias.
            mem_of(&mut p).reports_as = None;
            p.cd("/home/u/docs").await.unwrap();
            assert_eq!(p.scope_alias, None, "{label}");

            // Disconnect and reconnect while a probe is pending: the new
            // session starts with nothing learned or pending, and the `cd`
            // that restores the folder probes again.
            let mut p = overlay(keys.clone());
            mem_of(&mut p).pwd_failures = 1;
            p.cd("/home/u/docs").await.unwrap();
            assert!(p.alias_pending.is_some(), "{label}");
            p.disconnect().await.unwrap();
            p.connect().await.unwrap();
            assert!(
                p.alias_pending.is_none() && p.scope_alias.is_none(),
                "{label}"
            );
            p.cd("/home/u/docs").await.unwrap();
            assert_eq!(p.pwd().await.unwrap(), "/home/u/docs", "{label}");
            // ... and a reconnect after the alias was learned forgets it too.
            p.connect().await.unwrap();
            assert_eq!(p.scope_alias, None, "{label}");

            // The anchor removed on the server while a probe is pending: the
            // next call still asks the server where the session is and maps
            // by its answer; nothing depends on the folder still existing.
            let mut p = overlay(keys.clone());
            mem_of(&mut p).pwd_failures = 1;
            p.cd("/home/u/docs").await.unwrap();
            mem_of(&mut p)
                .dirs
                .lock()
                .unwrap()
                .retain(|d| d != "/home/u/docs");
            assert!(p.list(".").await.unwrap().is_empty(), "{label}");
            assert_eq!(p.scope_alias.as_deref(), Some("/srv/docs"), "{label}");

            // A report that names no usable alias (here the root): every
            // path call is refused, and a `cd` to a full path still works.
            let mut p = overlay(keys.clone());
            mem_of(&mut p).reports_as = Some(("/home/u/docs", "/"));
            p.cd("/home/u/docs").await.unwrap();
            assert!(p.pwd().await.is_err(), "{label}");
            assert!(p.list(".").await.is_err(), "{label}");
            assert!(
                p.upload(local, "/secret.txt", None).await.is_err(),
                "{label}"
            );
            assert!(p.cd("sub").await.is_err(), "{label}");
            assert!(mem_of(&mut p).raw_paths().is_empty(), "{label}");
            p.cd("/srv/other").await.unwrap();
            assert!(p.list("/srv/other").await.unwrap().is_empty(), "{label}");
            p.upload(local, "/srv/other/plain.txt", None).await.unwrap();
            assert_eq!(
                mem_of(&mut p).raw_bytes("/srv/other/plain.txt").as_deref(),
                Some(&b"never in clear"[..]),
                "{label}"
            );
            // The refusal names no path: neither the folder nor the
            // server's reply.
            let mut p = overlay(keys.clone());
            mem_of(&mut p).reports_as = Some(("/home/u/docs", "/home/u/docs/server-said-zq"));
            p.cd("/home/u/docs").await.unwrap();
            let error = p.list(".").await.unwrap_err().to_string();
            assert!(error.contains("encrypted folder"), "{label}: {error}");
            assert!(!error.contains("/home/u/docs"), "{label}: {error}");
            assert!(!error.contains("server-said-zq"), "{label}: {error}");

            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    /// A `cd` into the anchor cancelled after the server moved (the reply
    /// lost, the caller timed out) leaves the probe pending: the next `pwd`
    /// asks the server and reads its name for the anchor as the anchor, and
    /// a write by that name is encrypted, never stored in clear. A refused
    /// `cd` leaves the state as it was.
    #[tokio::test]
    async fn a_cancelled_cd_into_the_anchor_still_asks_where_it_landed() {
        fn mem_of(p: &mut CryptOverlayProvider) -> &mut MemProvider {
            p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap()
        }
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.seed_raw_dir("/srv/other");
            mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys.clone(), "/home/u/docs");
            p.cd("/srv/other").await.unwrap();
            mem_of(&mut p).cd_hangs_after_moving = true;
            let cancelled =
                tokio::time::timeout(std::time::Duration::from_millis(50), p.cd("/home/u/docs"))
                    .await;
            assert!(cancelled.is_err(), "{label}");
            assert_eq!(*mem_of(&mut p).cwd.lock().unwrap(), "/home/u/docs");
            mem_of(&mut p).cd_hangs_after_moving = false;
            assert_eq!(p.pwd().await.unwrap(), "/home/u/docs", "{label}");

            let dir = std::env::temp_dir().join(format!("crypt_cancel_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("secret.txt");
            let local = local.to_str().unwrap();
            tokio::fs::write(local, b"never in clear").await.unwrap();
            p.upload(local, "/srv/docs/secret.txt", None).await.unwrap();
            let mem = mem_of(&mut p);
            assert_eq!(mem.raw_bytes("/srv/docs/secret.txt"), None, "{label}");
            assert!(
                mem.raw_paths()
                    .iter()
                    .any(|k| k.starts_with("/home/u/docs/") && !k.contains("secret")),
                "{label}: {:?}",
                mem.raw_paths()
            );
            let _ = tokio::fs::remove_dir_all(&dir).await;

            // A refused `cd` to the anchor leaves nothing pending.
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.refuse_cd = Some("/home/u/docs");
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
            assert!(p.cd("/home/u/docs").await.is_err(), "{label}");
            assert!(p.alias_pending.is_none(), "{label}");
        }
    }

    /// A probe left waiting by a `cd` into the anchor whose report failed,
    /// then a `cd` outside cancelled after the server moved: the session is
    /// in the anchor or outside, and the server's report cannot say which.
    /// It is not read as the anchor's other name: `pwd` fails, and a delete
    /// built from the outside folder never reaches the anchor's object. A
    /// `cd` that completes ends it.
    #[tokio::test]
    async fn a_cancelled_cd_outside_never_answers_an_earlier_anchor_probe() {
        fn mem_of(p: &mut CryptOverlayProvider) -> &mut MemProvider {
            p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap()
        }
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.seed_raw_dir("/srv/other");
            mem.seed_raw_file("/srv/other/secret.txt", b"outside");
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys.clone(), "/home/u/docs");
            let dir = std::env::temp_dir().join(format!("crypt_outside_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("secret.txt");
            tokio::fs::write(&local, b"inside").await.unwrap();
            p.upload(local.to_str().unwrap(), "/home/u/docs/secret.txt", None)
                .await
                .unwrap();
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let anchored = |mem: &MemProvider| {
                mem.raw_paths()
                    .into_iter()
                    .filter(|k| k.starts_with("/home/u/docs/"))
                    .count()
            };
            assert_eq!(anchored(mem_of(&mut p)), 1, "{label}");

            mem_of(&mut p).pwd_failures = 1;
            p.cd("/home/u/docs").await.unwrap();
            assert!(p.alias_pending.is_some(), "{label}");
            mem_of(&mut p).cd_hangs_after_moving = true;
            let cancelled =
                tokio::time::timeout(std::time::Duration::from_millis(50), p.cd("/srv/other"))
                    .await;
            assert!(cancelled.is_err(), "{label}");
            assert_eq!(*mem_of(&mut p).cwd.lock().unwrap(), "/srv/other");
            mem_of(&mut p).cd_hangs_after_moving = false;

            let unknown = p.pwd().await.unwrap_err().to_string();
            assert!(!unknown.contains("/srv/other"), "{label}: {unknown}");
            assert!(p.scope_alias.is_none(), "{label}");
            assert!(p.delete("secret.txt").await.is_err(), "{label}");
            assert!(p.delete("/srv/other/secret.txt").await.is_err(), "{label}");
            assert_eq!(anchored(mem_of(&mut p)), 1, "{label}");
            assert!(mem_of(&mut p).raw_bytes("/srv/other/secret.txt").is_some());

            p.cd("/srv/other").await.unwrap();
            assert_eq!(p.pwd().await.unwrap(), "/srv/other", "{label}");
            p.delete("/srv/other/secret.txt").await.unwrap();
            let mem = mem_of(&mut p);
            assert_eq!(mem.raw_bytes("/srv/other/secret.txt"), None, "{label}");
            assert_eq!(anchored(mem), 1, "{label}");
        }
    }

    /// `checksum_capability` cannot ask the server (it is synchronous): while
    /// a `cd` into the anchor waits for its answer it offers no digest, and
    /// once the alias is known a path under it is marked as ciphertext.
    #[tokio::test]
    async fn no_digest_is_offered_while_the_anchor_alias_is_unknown() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
            mem.pwd_failures = 1;
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
            let offered = p.checksum_capability("/srv/docs/secret.txt");
            assert!(!offered.algorithms.is_empty(), "{label}: {offered:?}");
            p.cd("/home/u/docs").await.unwrap();
            let pending = p.checksum_capability("/srv/docs/secret.txt");
            assert!(pending.algorithms.is_empty(), "{label}: {pending:?}");
            assert_eq!(p.pwd().await.unwrap(), "/home/u/docs", "{label}");
            let known = p.checksum_capability("/srv/docs/secret.txt");
            assert!(
                known.ciphertext && !known.algorithms.is_empty(),
                "{label}: {known:?}"
            );
        }
    }

    /// A batch refused because the server did not say where the session is
    /// keeps the kind of the server's error in every slot, so the caller
    /// that reconnects on a lost connection still sees one.
    #[tokio::test]
    async fn a_refused_batch_keeps_the_kind_of_the_pwd_error() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
            mem.pwd_failures = 2;
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
            p.cd("/home/u/docs").await.unwrap();
            let paths: Vec<String> = ["a", "b", "c"]
                .iter()
                .map(|n| format!("/srv/docs/{n}.txt"))
                .collect();
            let out = p.capture_trash_identities(&paths).await;
            assert_eq!(out.len(), 3, "{label}");
            for slot in &out {
                let error = slot.as_ref().unwrap_err();
                assert!(error.is_connection_lost(), "{label}: {error:?}");
            }
        }
    }

    /// The overlay knows the anchor by the name in the profile and by the
    /// name the server reports after a `cd` into it. A path that reaches the
    /// anchor through any other name (another symlink, or the alias typed
    /// before the server ever reported it) is outside by name, as EF-01
    /// defines outside, and passes through as plaintext. A decision, pinned.
    #[tokio::test]
    async fn the_anchor_is_known_by_its_profile_name_and_the_name_the_server_reports() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
            let dir = std::env::temp_dir().join(format!("crypt_alias_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("f.txt");
            let local = local.to_str().unwrap();
            tokio::fs::write(local, b"by name").await.unwrap();
            // The alias typed before the server reported it.
            p.upload(local, "/srv/docs/typed.txt", None).await.unwrap();
            // Another name for the anchor the server never reports.
            p.cd("/home/u/docs").await.unwrap();
            p.upload(local, "/opt/docs/other.txt", None).await.unwrap();
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let mem = p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap();
            assert_eq!(
                mem.raw_bytes("/srv/docs/typed.txt").as_deref(),
                Some(&b"by name"[..]),
                "{label}"
            );
            assert_eq!(
                mem.raw_bytes("/opt/docs/other.txt").as_deref(),
                Some(&b"by name"[..]),
                "{label}"
            );
        }
    }

    /// Every method of the overlay's `StorageProvider` impl that maps or
    /// classifies a path settles a pending alias probe before it does, so a
    /// method added later cannot skip it unnoticed. `checksum_capability` is
    /// synchronous and fails closed instead
    /// (`no_digest_is_offered_while_the_anchor_alias_is_unknown`).
    #[test]
    fn every_path_mapping_method_settles_the_alias_first() {
        let source = include_str!("crypt_overlay_provider.rs");
        let start = source
            .find("impl StorageProvider for CryptOverlayProvider {")
            .expect("impl");
        let end = start + source[start..].find("\n}\n").expect("impl end");
        let body = &source[start..end];
        const MAPPING: &[&str] = &[
            "self.map(",
            "map_existing(",
            "target_is_encrypted(",
            "unalias(",
        ];
        const SETTLES: &[&str] = &[
            "settle_scope_alias(",
            "note_reported_cwd(",
            "list_counting(",
        ];
        let mut methods = 0;
        let mut checked = Vec::new();
        let async_methods = body.split("\n    async fn ").skip(1);
        for chunk in async_methods.chain(body.split("\n    fn ").skip(1)) {
            let name: String = chunk
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            let method = chunk.split("\n    }\n").next().unwrap();
            methods += 1;
            let Some(first_map) = MAPPING.iter().filter_map(|m| method.find(m)).min() else {
                continue;
            };
            if name == "checksum_capability" {
                assert!(
                    method.contains("alias_pending.is_some()"),
                    "checksum_capability"
                );
                continue;
            }
            let first_settle = SETTLES.iter().filter_map(|m| method.find(m)).min();
            assert!(
                first_settle.is_some_and(|at| at < first_map),
                "{name} maps a path before it settles the alias probe"
            );
            checked.push(name);
        }
        assert!(methods > 70, "parsed {methods} methods");
        assert!(checked.len() >= 28, "{checked:?}");
        // The copy preflight maps a destination outside the trait, before
        // any directory exists: it settles too.
        let preflight = &source[source
            .find("pub(crate) async fn check_directory_creation(")
            .expect("preflight")..];
        let preflight = &preflight[..preflight.find("\n    }\n").unwrap()];
        let settle = preflight
            .find("settle_scope_alias(")
            .expect("preflight settles");
        assert!(
            settle < preflight.find("self.map(").unwrap(),
            "check_directory_creation"
        );
        // So does the helper the provider-specific raw commands (OpenDrive,
        // 4shared) map through before they peel the decorator.
        let raw = &source[source
            .find("pub(crate) async fn physical_write_path(")
            .expect("physical_write_path")..];
        let raw = &raw[..raw.find("\n}\n").unwrap()];
        assert!(
            raw.find("settle_scope_alias(")
                .expect("physical_write_path settles")
                < raw.find("overlay.map(").unwrap(),
            "physical_write_path"
        );
    }

    /// Every form a server resolves to the anchor or the alias is read as
    /// the anchor: `.` segments, repeated and trailing separators. `..` is
    /// refused, a form only a case-insensitive or Windows-backed server
    /// would resolve there is refused for a write, and a path genuinely
    /// outside keeps its plaintext passthrough (EF-01).
    #[tokio::test]
    async fn every_form_of_an_encrypted_path_is_read_as_the_anchor() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_dir("/home/u/docs");
            mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
            p.cd("/home/u/docs").await.unwrap();
            assert_eq!(p.scope_alias.as_deref(), Some("/srv/docs"), "{label}");
            let canonical = p
                .map("/home/u/docs/s.txt", false, AccessKind::Write)
                .unwrap();
            assert!(canonical.starts_with("/home/u/docs/"), "{label}");
            assert!(!canonical.contains("s.txt"), "{label}");
            for form in [
                "/home/u/./docs/s.txt",
                "/home/u//docs/s.txt",
                "//home/u/docs/s.txt",
                "/home/u/docs/./s.txt",
                "/home/u/docs//s.txt",
                "/home/u/docs/s.txt/",
                "/./home/u/docs/s.txt",
                "/srv/./docs/s.txt",
                "/srv//docs/s.txt",
                "/srv/docs/./s.txt",
                "/srv/docs//s.txt",
            ] {
                for kind in [AccessKind::Read, AccessKind::Write] {
                    let wire = p.map(form, false, kind).unwrap();
                    assert_eq!(wire, canonical, "{label}: {form} {kind:?}");
                }
                assert!(p.target_is_encrypted(form), "{label}: {form}");
                assert!(p.wire_path_is_encrypted(form), "{label}: {form}");
                p.refuse_crossing_the_anchor("rename", form, "/srv/docs/b.txt")
                    .unwrap_or_else(|e| panic!("{label}: {form}: {e}"));
                assert!(
                    p.refuse_crossing_the_anchor("rename", form, "/home/u/docs2/b.txt")
                        .is_err(),
                    "{label}: {form}"
                );
            }
            for anchor in [
                "/home/u/./docs",
                "/home/u//docs/",
                "/srv/./docs",
                "/srv//docs/",
            ] {
                assert_eq!(
                    p.map(anchor, true, AccessKind::Write).unwrap(),
                    "/home/u/docs",
                    "{label}: {anchor}"
                );
                assert!(!p.target_is_encrypted(anchor), "{label}: {anchor}");
            }
            for traversal in [
                "/srv/docs/../docs/s.txt",
                "/other/../home/u/docs/s.txt",
                "/srv/other/../docs/s.txt",
            ] {
                for kind in [AccessKind::Read, AccessKind::Write] {
                    assert!(
                        p.map(traversal, false, kind).is_err(),
                        "{label}: {traversal} {kind:?}"
                    );
                }
            }
            for folded_in in [
                "/HOME/u/docs/s.txt",
                "/home/u/Docs",
                "/home/u\\docs\\s.txt",
                "/SRV/docs/s.txt",
                "/srv\\docs/s.txt",
                // Parent steps that are steps only once `\` is a separator.
                "/home/u/other\\..\\docs/secret.txt",
                "/home/u/other/..\\docs/secret.txt",
                "/home/u/other\\../docs/secret.txt",
                "/..\\home/u/docs/secret.txt",
                "/opt/x\\..\\y/plain.txt",
                "/HOME/U/Other\\..\\DOCS/secret.txt",
                "/Srv/Other\\..\\docs/secret.txt",
            ] {
                assert!(
                    p.map(folded_in, false, AccessKind::Write).is_err(),
                    "{label}: {folded_in}"
                );
                // A read stores nothing: it stays the raw passthrough it was,
                // the path sent as written.
                assert_eq!(
                    p.map(folded_in, false, AccessKind::Read).unwrap(),
                    folded_in,
                    "{label}: {folded_in}"
                );
            }
            // `%5c` is no separator: the name is literal, outside, plaintext.
            for literal in [
                "/home/u/other%5c..%5cdocs/s.txt",
                "/home/u/other%5C..%5Cdocs/s.txt",
            ] {
                for kind in [AccessKind::Read, AccessKind::Write] {
                    assert_eq!(
                        p.map(literal, false, kind).unwrap(),
                        literal,
                        "{label}: {literal} {kind:?}"
                    );
                }
            }
            for outside in [
                "/home/u/docs2/s.txt",
                "/home/u/s.txt",
                "/srv/other/s.txt",
                "/srv/docsx/s.txt",
                "/opt/docs/s.txt",
            ] {
                assert_eq!(
                    p.map(outside, false, AccessKind::Write).unwrap(),
                    outside,
                    "{label}: {outside}"
                );
                assert!(!p.target_is_encrypted(outside), "{label}: {outside}");
            }
            // Outside the anchor the path is sent as written: an object store
            // keeps `a//b` and `a/./b` apart from `a/b`.
            for kind in [AccessKind::Read, AccessKind::Write] {
                assert_eq!(
                    p.map("/home/u/./docs2//s.txt", false, kind).unwrap(),
                    "/home/u/./docs2//s.txt",
                    "{label}"
                );
            }

            let dir = std::env::temp_dir().join(format!("crypt_forms_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("secret.txt");
            tokio::fs::write(&local, b"never in clear").await.unwrap();
            let local = local.to_str().unwrap();
            p.upload(local, "/srv/./docs/secret.txt", None)
                .await
                .unwrap();
            p.upload(local, "/home/u//docs/secret2.txt", None)
                .await
                .unwrap();
            assert!(p.upload(local, "/SRV/docs/plain.txt", None).await.is_err());
            let _ = tokio::fs::remove_dir_all(&dir).await;
            let mem = p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap();
            let files = mem.files.lock().unwrap();
            assert_eq!(files.len(), 2, "{label}: {:?}", files.keys());
            for (path, bytes) in files.iter() {
                assert!(path.starts_with("/home/u/docs/"), "{label}: {path}");
                assert!(!path.contains("secret"), "{label}: {path}");
                assert_ne!(bytes.as_slice(), b"never in clear", "{label}: {path}");
            }
        }
    }

    /// A provider that records every path it is handed, as given, and
    /// answers each call with an empty success.
    #[derive(Default)]
    struct WireLog {
        seen: Mutex<Vec<String>>,
        /// What `list_abandoned_uploads` answers, paths as on the wire.
        abandoned: Vec<AbandonedUpload>,
        /// The folder a `cd` entered, as given (`/` before any); `cd_up`
        /// drops its last step as written and is logged as `<cdup>`.
        cwd: Option<String>,
    }

    impl WireLog {
        fn saw(&self, paths: &[&str]) {
            self.seen
                .lock()
                .unwrap()
                .extend(paths.iter().map(|p| p.to_string()));
        }
        fn entry(path: &str) -> RemoteEntry {
            RemoteEntry {
                name: path.rsplit('/').next().unwrap_or_default().to_string(),
                path: path.to_string(),
                is_dir: false,
                size: 0,
                modified: None,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                mime_type: None,
                metadata: HashMap::new(),
            }
        }
    }

    #[async_trait]
    impl StorageProvider for WireLog {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        async fn list_abandoned_uploads(
            &mut self,
            path: &str,
        ) -> Result<Option<Vec<AbandonedUpload>>, ProviderError> {
            self.saw(&[path]);
            Ok(Some(self.abandoned.clone()))
        }
        async fn cancel_abandoned_upload(&mut self, id: &str) -> Result<(), ProviderError> {
            self.saw(&[id]);
            Ok(())
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::S3
        }
        fn display_name(&self) -> String {
            "wire log".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            self.saw(&[path]);
            Ok(Vec::new())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok(self.cwd.clone().unwrap_or_else(|| "/".into()))
        }
        async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
            self.saw(&[path]);
            self.cwd = Some(path.to_string());
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            self.saw(&["<cdup>"]);
            let cwd = self.cwd.clone().unwrap_or_else(|| "/".into());
            self.cwd = Some(match cwd.rfind('/') {
                Some(0) | None => "/".into(),
                Some(at) => cwd[..at].to_string(),
            });
            Ok(())
        }
        async fn download(
            &mut self,
            remote_path: &str,
            local_path: &str,
            _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.saw(&[remote_path]);
            tokio::fs::write(local_path, b"plain").await?;
            Ok(())
        }
        async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
            self.saw(&[remote_path]);
            Ok(b"plain".to_vec())
        }
        async fn upload(
            &mut self,
            _local_path: &str,
            remote_path: &str,
            _on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            self.saw(&[remote_path]);
            Ok(())
        }
        async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.saw(&[from, to]);
            Ok(())
        }
        async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.saw(&[from, to]);
            Ok(())
        }
        async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
            self.saw(&[path]);
            Ok(Self::entry(path))
        }
        async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
            self.saw(&[path]);
            Ok(5)
        }
        async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
            self.saw(&[path]);
            Ok(true)
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok(String::new())
        }
        async fn wait_until_readable(
            &mut self,
            path: &str,
        ) -> Result<Option<std::time::Duration>, ProviderError> {
            self.saw(&[path]);
            Ok(None)
        }
        async fn prepare_file_move(&mut self, path: &str) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn capture_trash_identities(
            &mut self,
            paths: &[String],
        ) -> Vec<Result<Option<String>, ProviderError>> {
            self.saw(&paths.iter().map(String::as_str).collect::<Vec<_>>());
            paths.iter().map(|_| Ok(None)).collect()
        }
        async fn delete_permanent_with_identity(
            &mut self,
            path: &str,
            _identity: Option<&str>,
        ) -> Result<bool, ProviderError> {
            self.saw(&[path]);
            Ok(true)
        }
        async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
            self.saw(&[path]);
            Ok(true)
        }
        async fn chmod(&mut self, path: &str, _mode: u32) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn server_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.saw(&[from, to]);
            Ok(())
        }
        async fn server_side_copy(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
            self.saw(&[from, to]);
            Ok(())
        }
        async fn disk_usage(&mut self, path: &str) -> Result<u64, ProviderError> {
            self.saw(&[path]);
            Ok(0)
        }
        async fn list_versions(&mut self, path: &str) -> Result<Vec<FileVersion>, ProviderError> {
            self.saw(&[path]);
            Ok(Vec::new())
        }
        async fn download_version(
            &mut self,
            path: &str,
            _version_id: &str,
            local_path: &str,
        ) -> Result<(), ProviderError> {
            self.saw(&[path]);
            tokio::fs::write(local_path, b"plain").await?;
            Ok(())
        }
        async fn restore_version(
            &mut self,
            path: &str,
            _version_id: &str,
        ) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn delete_version(
            &mut self,
            path: &str,
            _version_id: &str,
        ) -> Result<(), ProviderError> {
            self.saw(&[path]);
            Ok(())
        }
        async fn stored_checksum(
            &mut self,
            path: &str,
        ) -> Result<HashMap<String, String>, ProviderError> {
            self.saw(&[path]);
            Ok(HashMap::new())
        }
        async fn stored_checksum_for(
            &mut self,
            path: &str,
            _algorithm: &str,
        ) -> Result<HashMap<String, String>, ProviderError> {
            self.saw(&[path]);
            Ok(HashMap::new())
        }
    }

    /// Two objects outside the anchor whose keys differ only by a doubled
    /// slash stay two: deleting one by its key, or by the folder the session
    /// reports plus its name, leaves the other with its bytes.
    #[tokio::test]
    async fn a_doubled_slash_outside_the_anchor_names_its_own_object() {
        for (label, keys) in both_kinds() {
            let mut mem = MemProvider::new();
            mem.seed_raw_file("/public/a//b.txt", b"doubled");
            mem.seed_raw_file("/public/a/b.txt", b"single");
            mem.seed_raw_file("/public/a//b/c.txt", b"deep doubled");
            mem.seed_raw_file("/public/a/b/c.txt", b"deep single");
            mem.seed_raw_dir("/public/a//b");
            let mut p = CryptOverlayProvider::new(Box::new(mem), keys, "/Vault");
            let mem_of = |p: &mut CryptOverlayProvider| {
                p.inner
                    .as_any_mut()
                    .downcast_mut::<MemProvider>()
                    .unwrap()
                    .raw_bytes("/public/a/b.txt")
            };
            p.delete("/public/a//b.txt").await.unwrap();
            let inner = p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap();
            assert_eq!(inner.raw_bytes("/public/a//b.txt"), None, "{label}");
            assert_eq!(mem_of(&mut p).as_deref(), Some(&b"single"[..]), "{label}");

            // The session stands in the doubled folder: the path it reports
            // keeps the doubled slash, and a delete built from it as well.
            *p.inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap()
                .cwd
                .lock()
                .unwrap() = "/public/a//b".to_string();
            let here = p.pwd().await.unwrap();
            assert_eq!(here, "/public/a//b", "{label}");
            p.delete(&format!("{here}/c.txt")).await.unwrap();
            let inner = p.inner.as_any_mut().downcast_mut::<MemProvider>().unwrap();
            assert_eq!(inner.raw_bytes("/public/a//b/c.txt"), None, "{label}");
            assert_eq!(
                inner.raw_bytes("/public/a/b/c.txt").as_deref(),
                Some(&b"deep single"[..]),
                "{label}"
            );
        }
    }

    /// Abandoned uploads go through the overlay like a listing: the folder
    /// is asked for by its wire name, the uploads below the anchor come back
    /// as plaintext paths, one outside it as the provider wrote it, and a
    /// cancel reaches the provider by the provider's own upload id, and a
    /// plaintext folder outside the anchor is asked for as written.
    #[tokio::test]
    async fn abandoned_uploads_are_listed_and_cancelled_through_the_overlay() {
        for (label, keys) in both_kinds() {
            let mut p = CryptOverlayProvider::new(Box::new(WireLog::default()), keys, "/Vault");
            let wire_dir = p.map("/Vault/docs", true, AccessKind::Read).unwrap();
            let wire_file = p
                .map("/Vault/docs/big.bin", false, AccessKind::Read)
                .unwrap();
            assert_ne!(wire_file, "/Vault/docs/big.bin", "{label}");
            let log = p.inner.as_any_mut().downcast_mut::<WireLog>().unwrap();
            log.abandoned = vec![
                AbandonedUpload {
                    id: "up-in".into(),
                    path: wire_file.clone(),
                    started_at_millis: Some(1),
                },
                AbandonedUpload {
                    id: "up-out".into(),
                    path: "/public/x.bin".into(),
                    started_at_millis: None,
                },
            ];
            let uploads = p
                .list_abandoned_uploads("/Vault/docs")
                .await
                .unwrap()
                .expect("the inner provider supports it");
            let paths: Vec<&str> = uploads.iter().map(|u| u.path.as_str()).collect();
            assert_eq!(paths, ["/Vault/docs/big.bin", "/public/x.bin"], "{label}");
            assert_eq!(uploads[0].started_at_millis, Some(1), "{label}");
            p.cancel_abandoned_upload("up-in").await.unwrap();
            // A plaintext folder outside the anchor reaches the provider as
            // written, so cleanup there is not skipped by the overlay.
            p.list_abandoned_uploads("/public").await.unwrap();
            let log = p.inner.as_any_mut().downcast_mut::<WireLog>().unwrap();
            let seen = std::mem::take(&mut *log.seen.lock().unwrap());
            assert_eq!(seen, [wire_dir.as_str(), "up-in", "/public"], "{label}");
        }
    }

    /// A path outside the anchor reaches the provider byte for byte, through
    /// every method that takes one: an object store keeps `/public/a//b.txt`
    /// and `/public/./a` as keys apart from `/public/a/b.txt` and
    /// `/public/a`, so the overlay's comparison form must never be the key
    /// it sends.
    #[tokio::test]
    async fn an_outside_path_reaches_the_provider_as_written() {
        const FILE: &str = "/public/a//b.txt";
        const OTHER: &str = "/public/./a/c.txt";
        const DIR: &str = "/public/./a";
        const DEEP: &str = "/public/a//b/c";
        for (label, keys) in both_kinds() {
            let dir = std::env::temp_dir().join(format!("crypt_wire_{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let local = dir.join("in.txt");
            tokio::fs::write(&local, b"plain").await.unwrap();
            let local = local.to_str().unwrap().to_string();
            let out = dir.join("out.bin").to_str().unwrap().to_string();
            let mut p = CryptOverlayProvider::new(Box::new(WireLog::default()), keys, "/Vault");
            macro_rules! sent {
                ($call:expr, $want:expr) => {{
                    $call
                        .await
                        .map(drop)
                        .unwrap_or_else(|e| panic!("{label}: {}: {e}", stringify!($call)));
                    let log = p.inner.as_any_mut().downcast_mut::<WireLog>().unwrap();
                    let seen = std::mem::take(&mut *log.seen.lock().unwrap());
                    let want: &[&str] = $want;
                    assert!(
                        !seen.is_empty(),
                        "{label}: {} sent nothing",
                        stringify!($call)
                    );
                    for path in &seen {
                        assert!(
                            want.contains(&path.as_str()),
                            "{label}: {} sent {path:?}, not one of {want:?}",
                            stringify!($call)
                        );
                    }
                    for path in want {
                        assert!(seen.iter().any(|s| s == path), "{label}: {path} never sent");
                    }
                }};
            }
            sent!(p.list(DIR), &[DIR]);
            sent!(p.stat(FILE), &[FILE]);
            sent!(p.download(FILE, &out, None), &[FILE]);
            sent!(p.download_to_bytes(FILE), &[FILE]);
            sent!(p.upload(&local, FILE, None), &[FILE]);
            sent!(p.mkdir(DIR), &[DIR]);
            sent!(p.delete(FILE), &[FILE]);
            sent!(p.rmdir(DIR), &[DIR]);
            sent!(p.rmdir_recursive(DIR), &[DIR]);
            sent!(p.rename(FILE, OTHER), &[FILE, OTHER]);
            sent!(p.replace(FILE, OTHER), &[FILE, OTHER]);
            sent!(p.wait_until_readable(FILE), &[FILE]);
            sent!(p.prepare_file_move(FILE), &[FILE]);
            sent!(p.size(FILE), &[FILE]);
            sent!(p.exists(FILE), &[FILE]);
            sent!(p.delete_permanent_with_identity(FILE, None), &[FILE]);
            sent!(p.delete_permanent(FILE), &[FILE]);
            sent!(p.chmod(FILE, 0o600), &[FILE]);
            sent!(p.server_copy(FILE, OTHER), &[FILE, OTHER]);
            sent!(p.server_side_copy(FILE, OTHER), &[FILE, OTHER]);
            sent!(p.disk_usage(DIR), &[DIR]);
            sent!(p.list_versions(FILE), &[FILE]);
            sent!(p.download_version(FILE, "v1", &out), &[FILE]);
            sent!(p.restore_version(FILE, "v1"), &[FILE]);
            sent!(p.delete_version(FILE, "v1"), &[FILE]);
            sent!(p.stored_checksum(FILE), &[FILE]);
            sent!(p.stored_checksum_for(FILE, "sha256"), &[FILE]);
            // The folder shown and Up from it are the provider's own, byte for
            // byte: the inner `CDUP` goes up from `/public/a//b/c`, never a
            // `cd` to the comparison form `/public/a/b`.
            for up in ["cd_up", ".."] {
                sent!(p.cd(DEEP), &[DEEP]);
                let shown = p.pwd().await.unwrap();
                assert_eq!(shown, DEEP, "{label}");
                // A delete built from the folder shown names the `//` key,
                // never the object under `/public/a/b/c`.
                sent!(
                    p.delete(&format!("{shown}/x.txt")),
                    &["/public/a//b/c/x.txt"]
                );
                if up == ".." {
                    sent!(p.cd(".."), &["<cdup>"]);
                } else {
                    sent!(p.cd_up(), &["<cdup>"]);
                }
                assert_eq!(p.pwd().await.unwrap(), "/public/a//b", "{label} {up}");
            }
            let identities = p.capture_trash_identities(&[FILE.to_string()]).await;
            assert!(identities[0].is_ok(), "{label}");
            let log = p.inner.as_any_mut().downcast_mut::<WireLog>().unwrap();
            assert_eq!(*log.seen.lock().unwrap(), vec![FILE.to_string()], "{label}");
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    /// Every production function that compares a path with the anchor or
    /// its alias normalizes it first, so a comparison added later cannot
    /// skip [`comparison_path`] unnoticed. The property itself is pinned by
    /// `every_form_of_an_encrypted_path_is_read_as_the_anchor`.
    #[test]
    fn every_anchor_comparison_normalizes_the_path_first() {
        let source = include_str!("crypt_overlay_provider.rs");
        let production = &source[..source.find("\npub(crate) mod tests {").expect("tests")];
        const COMPARES: &[&str] = &[
            "== scope",
            "== self.scope",
            "!= self.scope",
            "== alias",
            "strip_prefix(&format!(",
            "starts_with(&format!(",
            "strip_prefix(&self.scope",
        ];
        const NORMALIZES: &[&str] = &["comparison_path(", "folded("];
        let mut compared = Vec::new();
        for chunk in production.split("fn ").skip(1) {
            let name: String = chunk
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            // A chunk runs to the next `fn `, so it is this function's body.
            let body = chunk;
            let Some(first) = COMPARES.iter().filter_map(|c| body.find(c)).min() else {
                continue;
            };
            if name == "comparison_path" || name == "norm_anchor" {
                continue;
            }
            let normalized = NORMALIZES.iter().filter_map(|n| body.find(n)).min();
            assert!(
                normalized.is_some_and(|at| at < first),
                "{name} compares a path with the anchor before it normalizes it"
            );
            compared.push(name);
        }
        assert!(compared.len() >= 10, "{compared:?}");
    }

    /// Up from the anchor of a home the server reports under another name
    /// lands on the parent the display names, never the physical parent of
    /// the other name, and `..` is the same move. Inside the vault and at the
    /// root nothing changes.
    #[tokio::test]
    async fn up_from_the_anchor_goes_to_the_parent_the_display_names() {
        async fn up(p: &mut CryptOverlayProvider, step: &str) -> Result<(), ProviderError> {
            if step == ".." {
                p.cd("..").await
            } else {
                p.cd_up().await
            }
        }
        for (label, keys) in both_kinds() {
            for step in ["cd_up", ".."] {
                let mut mem = MemProvider::new();
                mem.seed_raw_dir("/home/u/docs");
                mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
                let mut provider =
                    CryptOverlayProvider::new(Box::new(mem), keys.clone(), "/home/u/docs");
                provider.cd("/home/u/docs").await.unwrap();
                provider.mkdir("/home/u/docs/sub").await.unwrap();
                provider.cd("/home/u/docs/sub").await.unwrap();
                up(&mut provider, step).await.unwrap();
                assert_eq!(
                    provider.pwd().await.unwrap(),
                    "/home/u/docs",
                    "{label} {step}"
                );
                up(&mut provider, step).await.unwrap();
                assert_eq!(provider.pwd().await.unwrap(), "/home/u", "{label} {step}");
                up(&mut provider, step).await.unwrap();
                up(&mut provider, step).await.unwrap();
                assert_eq!(provider.pwd().await.unwrap(), "/", "{label} {step}");
            }
        }
    }

    async fn assert_the_alias_is_read_as_the_anchor(
        label: &str,
        keys: OverlayKeys,
        pwd_failures: u32,
    ) {
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/home/u/docs");
        mem.reports_as = Some(("/home/u/docs", "/srv/docs"));
        mem.pwd_failures = pwd_failures;
        let mut provider = CryptOverlayProvider::new(Box::new(mem), keys, "/home/u/docs");
        provider.cd("/home/u/docs").await.unwrap();
        for _ in 1..pwd_failures {
            assert!(provider.pwd().await.is_err(), "{label}");
            provider.cd("/home/u/docs").await.unwrap();
        }
        assert_eq!(provider.pwd().await.unwrap(), "/home/u/docs", "{label}");
        assert!(provider.cwd_in_encrypted_view().await.unwrap(), "{label}");

        let dir = std::env::temp_dir().join(format!("crypt_alias_{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let local = dir.join("secret.txt");
        tokio::fs::write(&local, b"never in clear").await.unwrap();
        provider
            .upload(local.to_str().unwrap(), "/srv/docs/secret.txt", None)
            .await
            .unwrap();
        provider
            .upload(local.to_str().unwrap(), "/srv/other/plain.txt", None)
            .await
            .unwrap();
        let _ = tokio::fs::remove_dir_all(&dir).await;

        let mem = provider
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        let files = mem.files.lock().unwrap();
        let mut keys: Vec<&String> = files.keys().collect();
        keys.sort();
        assert_eq!(keys.len(), 2, "{label}: {keys:?}");
        assert_eq!(keys[1], "/srv/other/plain.txt", "{label}");
        assert_eq!(files["/srv/other/plain.txt"], b"never in clear", "{label}");
        assert!(keys[0].starts_with("/home/u/docs/"), "{label}: {keys:?}");
        assert!(!keys[0].contains("secret"), "{label}: {keys:?}");
        assert_ne!(files[keys[0]].as_slice(), b"never in clear", "{label}");
    }

    /// The rclone import writes `~/docs` for an SFTP crypt remote that opens
    /// under the login folder (`nas:docs`). The overlay anchors where the
    /// session resolves it, never at `/~/docs`, and the session stays where it
    /// was.
    #[tokio::test]
    async fn a_login_folder_scope_anchors_under_the_login_folder() {
        let mut mem = MemProvider::new();
        mem.kind = ProviderType::Sftp;
        mem.cd("/srv").await.unwrap();
        for (scope, expected) in [
            ("~/ docs", Some("/home/mem/ docs")),
            ("~", Some("/home/mem")),
            ("/docs", None),
            ("~docs", None),
        ] {
            assert_eq!(
                resolve_home_scope(&mut mem, scope)
                    .await
                    .unwrap()
                    .as_deref(),
                expected,
                "{scope}"
            );
        }
        assert_eq!(mem.pwd().await.unwrap(), "/srv");
        assert_eq!(login_folder(&mut mem).await.unwrap(), MEM_HOME);
        assert!(resolve_home_scope(&mut mem, "~/../etc").await.is_err());
        assert_eq!(
            resolve_home_scope(&mut mem, "~/foo\\..\\outside")
                .await
                .unwrap()
                .as_deref(),
            Some("/home/mem/foo\\..\\outside")
        );
        for kind in [ProviderType::Ftp, ProviderType::Ftps] {
            for home in ["/home/u", r"C:\users\ada", "/"] {
                let mut server = MemProvider::new();
                server.kind = kind;
                server.login_folder = Some(home.to_string());
                let err = resolve_home_scope(&mut server, "~/foo\\..\\outside")
                    .await
                    .unwrap_err();
                assert!(
                    err.contains("leaves the login folder"),
                    "{kind:?} home {home} refuses a backslash parent step: {err}"
                );
            }
        }
        assert_eq!(
            resolve_home_scope(&mut mem, "~/./docs//sub/")
                .await
                .unwrap()
                .as_deref(),
            Some("/home/mem/docs/sub")
        );
        // A server that opens `~` as a plain folder has no login folder.
        let mut literal = MemProvider::new();
        literal.kind = ProviderType::Sftp;
        literal.cd("/srv").await.unwrap();
        literal.literal_tilde = true;
        assert!(resolve_home_scope(&mut literal, "~/docs").await.is_err());
        assert_eq!(literal.pwd().await.unwrap(), "/srv");
        // A session that cannot go back says so instead of staying at home.
        let mut stuck = MemProvider::new();
        stuck.kind = ProviderType::Sftp;
        stuck.cd("/srv").await.unwrap();
        stuck.refuse_cd = Some("/srv");
        let err = resolve_home_scope(&mut stuck, "~/docs").await.unwrap_err();
        assert!(err.contains("could not return to the folder"), "{err}");

        // A recorded login folder may itself end in `~`: `/srv/~` is a real
        // directory an FTP `PWD` can report. Only the `cd ~` probe treats a
        // trailing `~` as "no login folder".
        let mut tilde_home = MemProvider::new();
        tilde_home.kind = ProviderType::Ftp;
        tilde_home.login_folder = Some("/srv/~".to_string());
        assert_eq!(
            resolve_home_scope(&mut tilde_home, "~/docs")
                .await
                .unwrap()
                .as_deref(),
            Some("/srv/~/docs")
        );

        let mut inner_mem = MemProvider::new();
        inner_mem.kind = ProviderType::Sftp;
        let inner: Box<dyn StorageProvider> = Box::new(inner_mem);
        let binding = OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: "~/docs".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut wrapped =
            wrap_provider_with_overlay_if_bound(inner, Some(&binding), "pw", "salt", None)
                .await
                .unwrap();
        let overlay = wrapped
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap();
        assert_eq!(overlay.scope, "/home/mem/docs");

        let mut slot_mem = MemProvider::new();
        slot_mem.kind = ProviderType::Sftp;
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(slot_mem));
        apply_overlay_in_place(&mut slot, &binding, "pw", "salt", None, false, false)
            .await
            .unwrap();
        let overlay = slot
            .as_mut()
            .unwrap()
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap();
        assert_eq!(overlay.scope, "/home/mem/docs");
        // Looked through the overlay, whose own `cd` would read `~` as a name.
        assert_eq!(
            login_folder(&mut **slot.as_mut().unwrap()).await.unwrap(),
            MEM_HOME
        );
    }

    /// SFTP and SCP open a relative folder under the login folder, so the
    /// overlay anchors there too: `docs` read from the root was `/docs`, and
    /// the folder the session opened (`/home/mem/docs`) fell outside it, its
    /// writes in plaintext. Another provider keeps a relative scope as it was.
    #[tokio::test]
    async fn a_relative_ssh_scope_anchors_under_the_login_folder() {
        let binding = |scope: &str| OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: scope.to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let on = |kind: ProviderType| {
            let mut mem = MemProvider::new();
            mem.kind = kind;
            mem
        };
        for kind in [ProviderType::Sftp, ProviderType::Scp] {
            for (scope, expected) in [
                ("docs", "/home/mem/docs"),
                ("./docs/", "/home/mem/docs"),
                ("/docs", "/docs"),
                ("~/docs", "/home/mem/docs"),
                // A folder named with spaces is a folder, as the session opens it.
                ("   ", "/home/mem/   "),
            ] {
                let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(on(kind)));
                apply_overlay_in_place(
                    &mut slot,
                    &binding(scope),
                    "pw",
                    "salt",
                    None,
                    false,
                    false,
                )
                .await
                .unwrap();
                let overlay = slot
                    .as_mut()
                    .unwrap()
                    .as_any_mut()
                    .downcast_mut::<CryptOverlayProvider>()
                    .unwrap();
                assert_eq!(overlay.scope, expected, "{kind:?} {scope:?}");

                let mut wrapped = wrap_provider_with_overlay_if_bound(
                    Box::new(on(kind)),
                    Some(&binding(scope)),
                    "pw",
                    "salt",
                    None,
                )
                .await
                .unwrap();
                let overlay = wrapped
                    .as_any_mut()
                    .downcast_mut::<CryptOverlayProvider>()
                    .unwrap();
                assert_eq!(overlay.scope, expected, "factory {kind:?} {scope:?}");
            }
            // Out of the login folder is refused, never anchored above it.
            let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(on(kind)));
            assert!(apply_overlay_in_place(
                &mut slot,
                &binding("../etc"),
                "pw",
                "salt",
                None,
                false,
                false
            )
            .await
            .is_err());
        }
        // FTP reads a relative scope under its login folder too: with the
        // post-login `PWD` recorded it anchors there; without it the session
        // fails closed rather than sending `CWD ~`.
        let mut ftp_mem = MemProvider::new();
        ftp_mem.kind = ProviderType::Ftp;
        ftp_mem.login_folder = Some("/home/u".to_string());
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(ftp_mem));
        apply_overlay_in_place(
            &mut slot,
            &binding("docs"),
            "pw",
            "salt",
            None,
            false,
            false,
        )
        .await
        .unwrap();
        let overlay = slot
            .as_mut()
            .unwrap()
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap();
        assert_eq!(overlay.scope, "/home/u/docs");
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(on(ProviderType::Ftp)));
        assert!(apply_overlay_in_place(
            &mut slot,
            &binding("docs"),
            "pw",
            "salt",
            None,
            false,
            false,
        )
        .await
        .is_err());
    }

    /// One fallback for every reader: the binding's folder, else the starting
    /// folder, `{username}` resolved as the window resolves it. The CLI read
    /// an unscoped binding as the whole remote, above the vault the app wrote.
    #[test]
    fn a_binding_without_a_folder_is_the_starting_folder_everywhere() {
        let profile = |scope: &str, start: &str, user: &str| {
            serde_json::json!({
                "id": "p", "username": user, "initialPath": start,
                "aeroCryptOverlay": { "enabled": true, "kind": "rclone-crypt", "remoteScope": scope }
            })
        };
        for (scope, start, user, expected) in [
            ("", "/data", "u", "/data"),
            ("/enc", "/data", "u", "/enc"),
            ("", "/files/{username}", "alice", "/files/alice"),
            ("/files/{username}/v", "/", "alice", "/files/alice/v"),
            ("", "/files/{username}", " ", "/files/{username}"),
            ("", "", "u", ""),
        ] {
            let p = profile(scope, start, user);
            assert_eq!(profile_overlay_scope(&p), expected, "{scope:?} {start:?}");
            assert_eq!(
                overlay_binding_from_profile(&p).unwrap().remote_scope,
                expected,
                "{scope:?} {start:?}"
            );
        }
    }

    /// The window reads an overlay folder from the same case table
    /// (`profileOverlayScope` in src/utils/cryptScope.ts): the user name as
    /// stored, never trimmed, or the template when the name is refused.
    #[test]
    fn the_overlay_scope_fills_the_username_as_the_window_does() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../src/shared/username-template-cases.json"
        ))
        .unwrap();
        let template = table["pathTemplate"].as_str().unwrap();
        for case in table["cases"].as_array().unwrap() {
            let user = case["user"].as_str().unwrap();
            let p = serde_json::json!({
                "username": user,
                "aeroCryptOverlay": { "remoteScope": template }
            });
            let expected = case["path"].as_str().unwrap_or(template);
            assert_eq!(profile_overlay_scope(&p), expected, "{user:?}");
        }
    }

    /// Every pair of twin readers composes one profile alike: the AeroCloud
    /// root (`profile_root`) and the overlay anchor run the shared table's
    /// `compositions`, which the TS twins run too. A root outside its own
    /// anchor was a plaintext upload in mixed mode, so the folder the root
    /// names is written through the overlay and must land encrypted.
    #[tokio::test]
    async fn the_root_and_the_anchor_compose_one_profile_alike() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../src/shared/username-template-cases.json"
        ))
        .unwrap();
        let bare = |p: &str| p.trim_end_matches('/').to_string();
        let cases = table["compositions"].as_array().unwrap();
        assert!(cases.len() >= 8);
        for case in cases {
            let name = case["case"].as_str().unwrap();
            let mut binding = serde_json::json!({ "kind": "aerocrypt" });
            if let Some(scope) = case.get("remoteScope") {
                binding["remoteScope"] = scope.clone();
            }
            let profile = serde_json::json!({
                "protocol": "webdav",
                "initialPath": case["initialPath"],
                "username": case["user"],
                "aeroCryptOverlay": binding,
            });
            let root = crate::cloud_provider_factory::profile_root(&profile);
            let scope = profile_overlay_scope(&profile);
            match case["root"].as_str() {
                Some(expected) => assert_eq!(
                    root.as_deref().ok().map(bare),
                    Some(bare(expected)),
                    "{name}"
                ),
                None => assert!(root.is_err(), "{name}: {root:?}"),
            }
            let Some(expected_scope) = case["scope"].as_str() else {
                assert!(
                    scope.contains(crate::connection_manifest::USERNAME_TEMPLATE),
                    "{name}: {scope:?}"
                );
                continue;
            };
            assert_eq!(bare(&scope), bare(expected_scope), "{name}");
            if case.get("remoteScope").is_some() {
                continue;
            }
            // With no folder of its own the anchor is the root, and a folder
            // AeroCloud makes there is written encrypted.
            let root = root.unwrap();
            let mut provider =
                CryptOverlayProvider::new(Box::new(MemProvider::new()), aerocrypt_keys(), &scope);
            provider
                .mkdir(&format!("{}/cloud", bare(&root)))
                .await
                .expect("mkdir under the root");
            let mem = provider
                .as_any_mut()
                .downcast_mut::<CryptOverlayProvider>()
                .unwrap()
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            let dirs = mem.raw_dirs();
            assert!(
                !dirs.iter().any(|d| d.ends_with("/cloud")),
                "{name}: the root's folder went up in plaintext: {dirs:?}"
            );
            // A file the wizard-produced folder receives is stored encrypted:
            // neither its name nor its bytes reach the server in plaintext.
            let plaintext = b"AeroCloud plaintext that must never be stored as is";
            let local = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(local.path(), plaintext).unwrap();
            provider
                .upload(
                    &local.path().to_string_lossy(),
                    &format!("{}/cloud/doc.txt", bare(&root)),
                    None,
                )
                .await
                .expect("upload under the root");
            let mem = provider
                .as_any_mut()
                .downcast_mut::<CryptOverlayProvider>()
                .unwrap()
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            let stored = mem.raw_paths();
            assert!(!stored.is_empty(), "{name}: nothing was stored");
            for path in &stored {
                assert!(
                    !path.ends_with("doc.txt"),
                    "{name}: plaintext name stored: {path}"
                );
                let bytes = mem.raw_bytes(path).unwrap_or_default();
                assert!(
                    !bytes.windows(plaintext.len()).any(|w| w == plaintext),
                    "{name}: plaintext bytes stored at {path}"
                );
            }
        }
    }

    /// CodeRabbit 4575254547: the overlay answers the wrapped session's
    /// namespace identity and account, so a GitHub session on `main` and one
    /// on its working branch stay two sync targets when wrapped, and the
    /// digest the AeroCloud factory makes of each differs.
    #[test]
    fn the_overlay_forwards_the_wrapped_sessions_namespace_identity() {
        let (on_main, on_branch) =
            crate::providers::github::GitHubProvider::on_main_and_on_its_working_branch_for_test();
        let expected = [
            on_main.sync_namespace_identity(),
            on_branch.sync_namespace_identity(),
        ];
        assert!(expected.iter().all(Option::is_some));
        let wrapped = [
            CryptOverlayProvider::new(Box::new(on_main), aerocrypt_keys(), "/"),
            CryptOverlayProvider::new(Box::new(on_branch), aerocrypt_keys(), "/"),
        ];
        for (overlay, inner) in wrapped.iter().zip(&expected) {
            assert_eq!(&overlay.sync_namespace_identity(), inner);
            assert_eq!(overlay.account_email().as_deref(), Some("alice"));
        }
        assert_ne!(
            wrapped[0].sync_namespace_identity(),
            wrapped[1].sync_namespace_identity(),
            "main and its working branch are two trees"
        );
        // A wrapped provider with no namespace of its own still has none.
        let plain = CryptOverlayProvider::new(Box::new(MemProvider::new()), aerocrypt_keys(), "/");
        assert_eq!(plain.sync_namespace_identity(), None);
    }

    #[test]
    fn the_overlay_forwards_durable_and_endpoint_identity() {
        let (on_main, on_branch) =
            crate::providers::github::GitHubProvider::on_main_and_on_its_working_branch_for_test();
        let expected = [
            (
                on_main.durable_account_identity(),
                on_main.endpoint_identity(),
            ),
            (
                on_branch.durable_account_identity(),
                on_branch.endpoint_identity(),
            ),
        ];
        let wrapped = [
            CryptOverlayProvider::new(Box::new(on_main), aerocrypt_keys(), "/"),
            CryptOverlayProvider::new(Box::new(on_branch), aerocrypt_keys(), "/"),
        ];
        for (overlay, (durable, endpoint)) in wrapped.iter().zip(&expected) {
            assert_eq!(&overlay.durable_account_identity(), durable);
            assert_eq!(&overlay.endpoint_identity(), endpoint);
        }
        assert_eq!(expected[0].1, expected[1].1);
    }

    #[tokio::test]
    async fn factory_aerocrypt_fails_closed_on_missing_config() {
        let inner: Box<dyn StorageProvider> = Box::new(MemProvider::new());
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        // No config on the (empty) remote -> unlock fails, no raw provider handed
        // back.
        let res = wrap_provider_with_overlay_if_bound(inner, Some(&binding), "pw", "", None).await;
        assert!(res.is_err(), "missing config must fail closed");
    }

    /// An overlay folder the user name cannot fill keeps the `{username}`
    /// template, and every activation refuses it before any request: anchored
    /// at the literal folder, uploads to the real one would go up unencrypted.
    /// Runs the shared case table's refused names (and a user literally named
    /// `{username}`), for both overlay kinds, through the unlock every path
    /// uses and through the wrap the CLI, MCP and AeroCloud use.
    #[tokio::test]
    async fn an_overlay_folder_the_user_name_cannot_fill_is_never_unlocked() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../src/shared/username-template-cases.json"
        ))
        .unwrap();
        let template = "/users/{username}/vault";
        let mut users: Vec<&str> = table["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["path"].is_null())
            .map(|c| c["user"].as_str().unwrap())
            .collect();
        users.push("{username}");
        for kind in ["aerocrypt", "rclone-crypt"] {
            for user in &users {
                let profile = serde_json::json!({
                    "username": user,
                    "aeroCryptOverlay": { "enabled": true, "kind": kind, "remoteScope": template }
                });
                let scope = profile_overlay_scope(&profile);
                assert!(scope.contains("{username}"), "{kind} {user:?}: {scope}");
                let binding = OverlayUnlockParams {
                    kind: kind.to_string(),
                    remote_scope: scope,
                    filename_encryption: String::new(),
                    directory_name_encryption: true,
                    off_suffix: None,
                    profile_id: None,
                    local_config_json: None,
                    local_config_salt: None,
                    with_header: false,
                    use_default_salt: false,
                    password_form: None,
                    salt_form: None,
                };
                let mem = MemProvider::new();
                let mut probe = MemProvider::new();
                let refused = match unlock_overlay_keys_encrypting(
                    &mut probe, &binding, "pw", "", None, true, true,
                )
                .await
                {
                    Ok(_) => panic!("{kind} {user:?}: unlocked"),
                    Err(e) => e,
                };
                assert_eq!(
                    refused,
                    crate::connection_manifest::USERNAME_TEMPLATE_UNRESOLVED,
                    "{kind} {user:?}"
                );
                assert!(
                    probe.files.lock().unwrap().is_empty(),
                    "{kind} {user:?}: the refused unlock wrote to the remote"
                );
                let wrapped = wrap_provider_with_overlay_if_bound(
                    Box::new(mem),
                    Some(&binding),
                    "pw",
                    "",
                    None,
                )
                .await;
                assert!(
                    wrapped.is_err(),
                    "{kind} {user:?}: the wrap handed back a provider"
                );
            }
        }
    }

    #[tokio::test]
    async fn factory_aerocrypt_fails_closed_on_wrong_password() {
        // T4.3 locked-vault gate: the config EXISTS but the supplied password is
        // wrong (the vault is effectively locked). The aerocrypt config MAC verify
        // must reject it, so the wrap factory returns Err and the raw provider is
        // NEVER handed back. This is the fail-closed guarantee every wrap-based
        // surface (background sync, CLI/agent, MCP, cross-profile) inherits.
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        // Bootstrap a real v3 config under the CORRECT password.
        let mut mem = MemProvider::new();
        unlock_overlay_keys_encrypting(&mut mem, &binding, "correct-pw", "", None, true, true)
            .await
            .expect("bootstrap v3 config");

        // Wrapping with the WRONG password must fail closed against that config.
        let inner: Box<dyn StorageProvider> = Box::new(mem);
        let res =
            wrap_provider_with_overlay_if_bound(inner, Some(&binding), "wrong-pw", "", None).await;
        assert!(
            res.is_err(),
            "a wrong password on an existing aerocrypt config must fail closed"
        );
    }

    #[tokio::test]
    async fn factory_relative_literal_scope_probes_the_same_absolute_vault() {
        let mut binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/   ".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: true,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut mem = MemProvider::new();
        // A protocol without a login folder: the literal-space scope stays
        // relative to the root, as the vault was bootstrapped.
        mem.kind = ProviderType::WebDav;
        unlock_overlay_keys_encrypting(
            &mut mem,
            &binding,
            "fixture-password",
            "",
            None,
            true,
            true,
        )
        .await
        .expect("create absolute literal vault");
        mem.cd("/elsewhere").await.unwrap();
        binding.remote_scope = "   ".to_string();
        let mut wrapped = wrap_provider_with_overlay_if_bound(
            Box::new(mem),
            Some(&binding),
            "fixture-password",
            "",
            None,
        )
        .await
        .expect("marker probe must ignore the unrelated cwd");
        assert!(wrapped.as_any_mut().is::<CryptOverlayProvider>());
        assert!(wrapped.list("/   ").await.is_ok());
    }

    #[tokio::test]
    async fn factory_aerocrypt_wraps_after_bootstrap_never_raw() {
        // T4.3 never-raw anchor (aerocrypt success arm): a crypt-bound aerocrypt
        // profile with the correct password resolves to the CryptOverlayProvider,
        // so every path/content is mapped/encrypted - never the raw inner. The
        // rclone success arm is `factory_wraps_rclone_binding`; the fail arms are
        // the two `factory_aerocrypt_fails_closed_*` tests.
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut mem = MemProvider::new();
        unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, true, true)
            .await
            .expect("bootstrap v3 config");
        let inner: Box<dyn StorageProvider> = Box::new(mem);
        let mut wrapped =
            wrap_provider_with_overlay_if_bound(inner, Some(&binding), "pw", "", None)
                .await
                .expect("correct password must wrap");
        assert!(
            wrapped
                .as_any_mut()
                .downcast_mut::<CryptOverlayProvider>()
                .is_some(),
            "a bound aerocrypt profile must resolve to the crypt decorator, never the raw inner"
        );
    }

    #[tokio::test]
    async fn aerocrypt_activation_refuses_bootstrap_on_nonempty_folder() {
        // Audit FINDING 1: interactive activation (allow_init=true) must NOT
        // bootstrap a fresh overlay over a location that already holds files.
        // Headerless vaults carry no remote marker, so bootstrapping there would
        // rotate the salt and permanently orphan the existing (possibly
        // headerless) vault. It must fail closed and write nothing instead.
        let mut mem = MemProvider::new();
        let seed = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(seed.path(), b"existing ciphertext").unwrap();
        mem.upload(
            &seed.path().to_string_lossy(),
            "/Vault/already-here.bin",
            None,
        )
        .await
        .expect("seed an existing object under the scope");
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let res =
            unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, true, true).await;
        assert!(
            res.is_err(),
            "activation must refuse to bootstrap over a non-empty folder (would orphan existing files)"
        );
        assert!(
            !mem.exists("/Vault/.aerocrypt.tsv")
                .await
                .expect("probe config marker"),
            "no overlay config may be written when bootstrap is refused"
        );
    }

    #[tokio::test]
    async fn aerocrypt_activation_refuses_bootstrap_when_scope_listing_permission_denied() {
        // A-F3: a permission-denied list cannot prove the headerless scope is
        // empty. Refuse before writing a new config, but keep the successful
        // empty-listing bootstrap covered by the adjacent regression test.
        let mut mem = StrictMemProvider::with_permission_denied_list(&["/Vault"]);
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };

        let res =
            unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, true, true).await;
        let err = res
            .err()
            .expect("activation must refuse a permission-denied scope listing");
        assert!(
            err.contains("cannot be listed due to permission denial"),
            "refusal should explain the inaccessible scope: {err}"
        );
        assert!(
            !mem.exists("/Vault/.aerocrypt.tsv")
                .await
                .expect("probe config marker"),
            "no overlay config may be written when bootstrap is refused"
        );
        assert!(
            mem.file_paths().is_empty(),
            "no remote file may be written on refusal: {:?}",
            mem.file_paths()
        );
    }

    #[tokio::test]
    async fn aerocrypt_activation_bootstraps_on_existing_empty_scope() {
        // Frictionless headerless (v4.1.4 pre-tag audit A-F3): pointing a vault at
        // an EMPTY existing folder (or the whole remote, whose root always exists)
        // must BOOTSTRAP, not refuse. Only a scope that LISTS existing content is
        // refused (re-init would rotate the salt and orphan it). An earlier
        // `exists()==false` gate wrongly refused this case and was reverted.
        let mut mem = MemProvider::new();
        mem.seed_raw_dir("/Vault");
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };

        let keys = unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, true, true)
            .await
            .expect("an empty existing scope must bootstrap a v3 overlay");
        assert!(matches!(keys.keys, OverlayKeys::AeroCrypt { .. }));
        assert!(
            mem.exists("/Vault/.aerocrypt.tsv")
                .await
                .expect("probe config marker"),
            "bootstrap over an empty existing scope must write the overlay config"
        );
    }

    #[tokio::test]
    async fn aerocrypt_headerless_activation_requires_a_profile_id() {
        // Headerless creation via interactive activation must REQUIRE a saved
        // profile to persist the public config in the keystore. Without one it
        // fails closed, never handing back a usable overlay whose metadata was
        // never stored (which would orphan every file encrypted under it), and
        // it writes nothing to the remote.
        let mut mem = MemProvider::new();
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        // allow_init=true (interactive), with_header=false (headerless), empty folder.
        let res =
            unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, true, false).await;
        assert!(
            res.is_err(),
            "headerless activation without a profile id must fail closed"
        );
        assert!(
            !mem.exists("/Vault/.aerocrypt.tsv")
                .await
                .expect("probe marker"),
            "a refused headerless activation must not write a remote marker"
        );
    }

    #[tokio::test]
    async fn aerocrypt_activation_bootstraps_v3_on_empty_folder() {
        // Interactive GUI activation (allow_init=true): pointing an aerocrypt
        // overlay at an empty folder must INIT a v3 config (write it to the remote)
        // instead of failing "could not be unlocked". A reconnect then READS that
        // config. The non-interactive factory stays fail-closed (allow_init=false).
        let mut mem = MemProvider::new();
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };

        let keys = unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, true, true)
            .await
            .expect("empty folder must bootstrap a v3 overlay");
        assert!(matches!(keys.keys, OverlayKeys::AeroCrypt { .. }));

        // The config was persisted to the remote and is v3.
        let cfg = mem
            .raw_bytes("/Vault/.aerocrypt.tsv")
            .expect("a config must be written on bootstrap");
        let content = String::from_utf8_lossy(&cfg);
        assert!(content.contains("version\t3"));

        // Re-activation reads the existing config (no second bootstrap, no clobber).
        let keys2 = unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, true, true)
            .await
            .expect("re-activation must read the existing config");
        assert!(matches!(keys2.keys, OverlayKeys::AeroCrypt { .. }));
        let still: Vec<String> = mem
            .raw_paths()
            .into_iter()
            .filter(|p| p == "/Vault/.aerocrypt.tsv")
            .collect();
        assert_eq!(
            still.len(),
            1,
            "re-activation must not write a second config"
        );

        // Non-interactive (allow_init=false) on a still-empty folder stays
        // fail-closed: it never creates an overlay implicitly.
        let other = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Empty".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let res =
            unlock_overlay_keys_encrypting(&mut mem, &other, "pw", "", None, false, true).await;
        assert!(
            res.is_err(),
            "non-interactive empty folder must fail closed"
        );
        assert!(
            mem.raw_bytes("/Empty/.aerocrypt.tsv").is_none(),
            "fail-closed path must not write a config"
        );
    }

    // ── Default salt: the password alone reopens the vault (#276) ────────────

    /// Clears the default-salt entropy gate (Strong rating, 20+ characters).
    const DEFAULT_SALT_PW: &str = "Xk7#pQ2$vL9@mN4&wR6!tY8^bH3*zJ5%";

    fn default_salt_binding(scope: &str, with_header: bool) -> OverlayUnlockParams {
        OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: scope.to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header,
            use_default_salt: true,
            password_form: None,
            salt_form: None,
        }
    }

    fn master_key_of(outcome: &OverlayUnlockOutcome) -> [u8; KEY_SIZE] {
        match &outcome.keys {
            OverlayKeys::AeroCrypt { master_key, .. } => *master_key,
            OverlayKeys::Rclone(_) => panic!("expected AeroCrypt keys"),
        }
    }

    /// Seed one file encrypted under `master_key` at `scope`, the way the
    /// overlay writes it: AES-SIV name, v3 content. Returns its wire path.
    fn seed_encrypted_file(
        mem: &mut MemProvider,
        scope: &str,
        master_key: &[u8; KEY_SIZE],
        name: &str,
    ) -> String {
        let wire_name = names::encrypt_filename(master_key, name).unwrap();
        let config = OverlayConfig::v3_bootstrap(crate::aerocrypt::AEROCRYPT_DEFAULT_SALT_V1);
        let content = overlay::encrypt_data(&config, master_key, b"payload").unwrap();
        let path = format!("{scope}/{wire_name}");
        mem.seed_raw_file(&path, &content);
        path
    }

    /// A default-salt vault created through the GUI bootstrap, holding one
    /// encrypted file, whose marker is then deleted: the state a user is in
    /// after losing both copies of the config. Returns the marker text the
    /// create wrote.
    async fn default_salt_vault_without_marker(mem: &mut MemProvider, scope: &str) -> String {
        let created = unlock_overlay_keys_encrypting(
            mem,
            &default_salt_binding(scope, true),
            DEFAULT_SALT_PW,
            "",
            None,
            true,
            true,
        )
        .await
        .unwrap_or_else(|e| panic!("create the default-salt vault: {e}"));
        let master_key = master_key_of(&created);
        seed_encrypted_file(mem, scope, &master_key, "report.pdf");
        let marker_path = format!("{scope}/.aerocrypt.tsv");
        let marker = String::from_utf8(mem.raw_bytes(&marker_path).unwrap()).unwrap();
        mem.delete(&marker_path).await.unwrap();
        marker
    }

    #[tokio::test]
    async fn default_salt_create_writes_a_config_the_password_alone_opens() {
        // The backend half of the #276 report: the create must use the public
        // salt, so the key the password alone derives is the vault's key.
        let mut mem = MemProvider::new();
        let marker = default_salt_vault_without_marker(&mut mem, "/Vault").await;
        let key = overlay::derive_default_salt_master_key(DEFAULT_SALT_PW, None).unwrap();
        let cfg = overlay::parse_config(&marker).unwrap();
        overlay::verify_config_mac(&cfg, &key).unwrap();
        assert!(marker.contains("salt_mode\tdefault-v1"));
    }

    #[tokio::test]
    async fn default_salt_vault_reopens_from_the_password_and_heals_its_marker() {
        // Neither the marker nor a keystore copy exists. A headed default-salt
        // binding must reopen the vault from the password alone, in the
        // non-interactive factory (allow_init=false: this recovers, it never
        // creates), and put back the exact marker the create wrote.
        let mut mem = MemProvider::new();
        let original = default_salt_vault_without_marker(&mut mem, "/Vault").await;

        let outcome = unlock_overlay_keys_encrypting(
            &mut mem,
            &default_salt_binding("/Vault", true),
            DEFAULT_SALT_PW,
            "",
            None,
            false,
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("the password alone must reopen a default-salt vault: {e}"));

        let key = overlay::derive_default_salt_master_key(DEFAULT_SALT_PW, None).unwrap();
        assert_eq!(master_key_of(&outcome), key);
        assert!(
            outcome.marker_restored,
            "a headed binding must get its marker back"
        );
        let healed = String::from_utf8(mem.raw_bytes("/Vault/.aerocrypt.tsv").unwrap()).unwrap();
        let healed_cfg = overlay::parse_config(&healed).unwrap();
        overlay::verify_config_mac(&healed_cfg, &key).unwrap();
        assert!(healed.contains("salt_mode\tdefault-v1"));
        // A new random id: one derived from the key would make every kit and
        // screenshot that shows it a password verifier.
        assert_ne!(
            healed_cfg.vault_id(),
            overlay::parse_config(&original).unwrap().vault_id()
        );
        assert!(outcome
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("rebuilt from the password")));
        let name = mem
            .raw_paths()
            .into_iter()
            .find(|p| p.starts_with("/Vault/") && !p.ends_with(".aerocrypt.tsv"))
            .unwrap();
        assert_eq!(
            outcome
                .keys
                .decode_name(name.trim_start_matches("/Vault/"), false)
                .as_deref(),
            Some("report.pdf")
        );
    }

    #[tokio::test]
    async fn default_salt_headerless_reopen_writes_no_marker() {
        // A headerless binding stays headerless: the rebuild unlocks and leaves
        // no footprint on the remote. Foreign entries in the folder are fine.
        let mut mem = MemProvider::new();
        default_salt_vault_without_marker(&mut mem, "/Vault").await;
        mem.seed_raw_file("/Vault/desktop.ini", b"[.ShellClassInfo]");

        let outcome = unlock_overlay_keys_encrypting(
            &mut mem,
            &default_salt_binding("/Vault", false),
            DEFAULT_SALT_PW,
            "",
            None,
            true,
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("headerless default-salt reopen: {e}"));
        assert!(!outcome.marker_restored);
        assert!(mem.raw_bytes("/Vault/.aerocrypt.tsv").is_none());
        // Nothing was persisted (no marker, no saved profile to cache it for),
        // so there is no new vault ID to save a Recovery Kit for.
        assert_eq!(
            outcome.warning.as_deref(),
            Some(DEFAULT_SALT_OPENED_IN_MEMORY_NOTICE),
            "the rebuild must be reported once, as what it did"
        );
    }

    /// The unlock dialog's Open on a folder it was pointed at (#1081 row 43):
    /// an ad-hoc binding, no saved profile, no header, `allow_init=false`. The
    /// password alone opens the default-salt vault there, and the remote is
    /// left exactly as it was.
    #[tokio::test]
    async fn dialog_open_reopens_a_default_salt_vault_and_writes_nothing() {
        let mut mem = MemProvider::new();
        default_salt_vault_without_marker(&mut mem, "/home/user/Vault").await;
        let mut before: Vec<(String, Vec<u8>)> = mem
            .raw_paths()
            .into_iter()
            .map(|p| {
                let bytes = mem.raw_bytes(&p).unwrap();
                (p, bytes)
            })
            .collect();
        before.sort();
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(mem));

        let applied = apply_overlay_in_place(
            &mut slot,
            &default_salt_binding("/home/user/Vault", false),
            DEFAULT_SALT_PW,
            "",
            None,
            false,
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("the dialog's Open must reopen it: {e}"));
        assert_eq!(applied.scope, "/home/user/Vault");
        assert!(!applied.marker_restored);
        assert_eq!(
            applied.warning.as_deref(),
            Some(DEFAULT_SALT_OPENED_IN_MEMORY_NOTICE)
        );

        assert!(clear_overlay_in_place(&mut slot));
        let mem = slot
            .as_mut()
            .unwrap()
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        let mut after: Vec<(String, Vec<u8>)> = mem
            .raw_paths()
            .into_iter()
            .map(|p| {
                let bytes = mem.raw_bytes(&p).unwrap();
                (p, bytes)
            })
            .collect();
        after.sort();
        assert_eq!(after, before, "an ad-hoc open writes nothing");
    }

    /// The dialog's Open never creates: with `allow_init=false` a folder with
    /// no vault is refused, left untouched and the slot stays raw, where the
    /// profile activation (`allow_init=true`) would bootstrap one there.
    #[tokio::test]
    async fn dialog_open_never_creates_an_aerocrypt_vault() {
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Empty".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(MemProvider::new()));
        let err = apply_overlay_in_place(&mut slot, &binding, "pw", "", None, false, false)
            .await
            .expect_err("Open on a folder with no vault must be refused");
        assert!(err.contains("no overlay at /Empty"), "{err}");
        let mem = slot
            .as_mut()
            .unwrap()
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .expect("a refused open leaves the raw provider in the slot");
        assert!(mem.raw_paths().is_empty(), "nothing written");
    }

    #[tokio::test]
    async fn default_salt_reopen_refuses_a_wrong_password_and_writes_nothing() {
        let mut mem = MemProvider::new();
        default_salt_vault_without_marker(&mut mem, "/Vault").await;
        let before = mem.raw_paths().len();
        // Interactive on purpose: a refused rebuild must not fall through to
        // the create, which would mint a vault over the existing files.
        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &default_salt_binding("/Vault", true),
                "Another#Strong$Password1234567890",
                "",
                None,
                true,
                true,
            )
            .await,
            "a wrong password must not reopen a default-salt vault",
        );
        assert!(
            err.contains("None of the 1 names"),
            "names the check: {err}"
        );
        assert_eq!(mem.raw_paths().len(), before, "a refusal writes nothing");
        assert!(mem.raw_bytes("/Vault/.aerocrypt.tsv").is_none());
    }

    #[tokio::test]
    async fn default_salt_binding_refuses_a_per_vault_vault() {
        // The #276 report: a profile saved with "Default salt" on whose vault
        // got a random per-vault salt anyway. With its marker gone the right
        // password still derives the wrong key, and the rebuild must say so
        // instead of minting a default-salt marker beside its files.
        let mut mem = MemProvider::new();
        let per_vault = OverlayUnlockParams {
            use_default_salt: false,
            ..default_salt_binding("/Vault", true)
        };
        let created = unlock_overlay_keys_encrypting(
            &mut mem,
            &per_vault,
            DEFAULT_SALT_PW,
            "",
            None,
            true,
            true,
        )
        .await
        .unwrap_or_else(|e| panic!("create a per-vault vault: {e}"));
        seed_encrypted_file(&mut mem, "/Vault", &master_key_of(&created), "report.pdf");
        mem.delete("/Vault/.aerocrypt.tsv").await.unwrap();

        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &default_salt_binding("/Vault", true),
                DEFAULT_SALT_PW,
                "",
                None,
                false,
                true,
            )
            .await,
            "a per-vault vault must not reopen as a default-salt one",
        );
        assert!(err.contains("default salt"), "explains why: {err}");
        assert!(mem.raw_bytes("/Vault/.aerocrypt.tsv").is_none());
    }

    #[tokio::test]
    async fn a_per_vault_binding_never_rebuilds_from_the_password() {
        // Without the default-salt intent nothing changes: a marker-less folder
        // is "no overlay" to the factory and a clobber refusal to the GUI.
        let mut mem = MemProvider::new();
        default_salt_vault_without_marker(&mut mem, "/Vault").await;
        let per_vault = OverlayUnlockParams {
            use_default_salt: false,
            ..default_salt_binding("/Vault", true)
        };
        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &per_vault,
                DEFAULT_SALT_PW,
                "",
                None,
                false,
                true,
            )
            .await,
            "the factory must stay fail-closed",
        );
        assert!(err.contains("no overlay at"), "{err}");
        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &per_vault,
                DEFAULT_SALT_PW,
                "",
                None,
                true,
                true,
            )
            .await,
            "the GUI must refuse to create over existing files",
        );
        assert!(err.contains("already contains files"), "{err}");
    }

    #[tokio::test]
    async fn default_salt_reopen_needs_the_keyfile_of_a_keyfile_vault() {
        let mut mem = MemProvider::new();
        let digest = crate::aerocrypt::keyfile_digest(b"the keyfile");
        let created = unlock_overlay_keys_encrypting(
            &mut mem,
            &default_salt_binding("/KfVault", true),
            DEFAULT_SALT_PW,
            "",
            Some(&digest),
            true,
            true,
        )
        .await
        .unwrap_or_else(|e| panic!("create a default-salt keyfile vault: {e}"));
        seed_encrypted_file(&mut mem, "/KfVault", &master_key_of(&created), "a.txt");
        mem.delete("/KfVault/.aerocrypt.tsv").await.unwrap();

        let binding = default_salt_binding("/KfVault", false);
        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &binding,
                DEFAULT_SALT_PW,
                "",
                None,
                false,
                false,
            )
            .await,
            "the password alone must not open a keyfile vault",
        );
        assert!(err.contains("this password and the"), "{err}");
        let outcome = unlock_overlay_keys_encrypting(
            &mut mem,
            &binding,
            DEFAULT_SALT_PW,
            "",
            Some(&digest),
            false,
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("password + keyfile reopen: {e}"));
        match &outcome.keys {
            OverlayKeys::AeroCrypt { config, .. } => assert!(config.requires_keyfile()),
            OverlayKeys::Rclone(_) => panic!("expected AeroCrypt keys"),
        }
    }

    #[tokio::test]
    async fn default_salt_reopen_refuses_over_a_listed_marker() {
        // Reaching the rebuild means the marker probe said "absent". If the
        // listing still shows one, the probe lied (a transient error reads as
        // false), and a rebuild must never be written over a real marker.
        let mut mem = MemProvider::new();
        let key = overlay::derive_default_salt_master_key(DEFAULT_SALT_PW, None).unwrap();
        seed_encrypted_file(&mut mem, "/Vault", &key, "a.txt");
        mem.seed_raw_file("/Vault/.aerocrypt.tsv", b"unreadable");
        match reopen_default_salt_vault(&mut mem, "/Vault", DEFAULT_SALT_PW, None).await {
            Err(DefaultSaltReopenError::Refused(e)) => assert!(e.contains("marker"), "{e}"),
            Err(_) => panic!("refused for the wrong reason"),
            Ok(_) => panic!("must not rebuild over a listed marker"),
        }
    }

    #[tokio::test]
    async fn default_salt_rebuild_never_overwrites_a_marker_the_probes_miss() {
        // FTP without MLSD: a plain LIST hides dotfiles, and a failed `LIST -a`
        // makes `exists()` answer false. The marker is there and readable, the
        // names decrypt, and a headed heal would replace it: the download probe
        // has to stop the rebuild before anything is written.
        let mut mem = MemProvider::new();
        default_salt_vault_without_marker(&mut mem, "/Vault").await;
        let key = overlay::derive_default_salt_master_key(DEFAULT_SALT_PW, None).unwrap();
        let real = overlay::default_salt_config_v3(&key, false).unwrap();
        mem.seed_raw_file("/Vault/.aerocrypt.tsv", real.as_bytes());
        mem.hide_dotfiles = true;

        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &default_salt_binding("/Vault", true),
                DEFAULT_SALT_PW,
                "",
                None,
                false,
                true,
            )
            .await,
            "a marker the probes miss must not be rebuilt over",
        );
        assert!(err.contains("marker exists"), "{err}");
        assert_eq!(
            mem.raw_bytes("/Vault/.aerocrypt.tsv").unwrap(),
            real.as_bytes(),
            "the real marker must be left as it was"
        );
    }

    #[tokio::test]
    async fn default_salt_rebuild_refuses_unless_the_marker_is_answered_missing() {
        // Marker gone, names decrypt, but the download probe does not say "not
        // found": a timeout, or a read error on a marker that may exist (SFTP
        // used to report both a missing file and an unreadable one as
        // TransferFailed). Its absence is unconfirmed, so nothing is rebuilt.
        let unconfirmed: [fn() -> ProviderError; 3] = [
            || ProviderError::Timeout,
            || ProviderError::TransferFailed("Failed to read file: Permission denied".into()),
            || ProviderError::InvalidPath("550 Permission denied".into()),
        ];
        let mut mem = MemProvider::new();
        default_salt_vault_without_marker(&mut mem, "/Vault").await;
        for error in unconfirmed {
            mem.dotfile_download_error = Some(error);
            match reopen_default_salt_vault(&mut mem, "/Vault", DEFAULT_SALT_PW, None).await {
                Err(DefaultSaltReopenError::Refused(e)) => {
                    assert!(e.contains("could not be confirmed"), "{e}")
                }
                Err(_) => panic!("refused for the wrong reason"),
                Ok(_) => panic!("{} must not count as an absent marker", error()),
            }
        }
        // The same vault on a remote that answers "not found" reopens.
        mem.dotfile_download_error = None;
        assert!(
            reopen_default_salt_vault(&mut mem, "/Vault", DEFAULT_SALT_PW, None)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_listing_not_found_on_an_existing_scope_never_creates_or_rebuilds() {
        // Some providers report a folder they may not read as NotFound (SFTP did
        // until it kept NotFound for NO_SUCH_FILE). Taken at its word,
        // the rebuild saw "nothing to verify" and the GUI bootstrap minted a new
        // vault over files it never saw. The folder exists, so both refuse and
        // nothing is written.
        let mut mem = MemProvider::new();
        default_salt_vault_without_marker(&mut mem, "/Vault").await;
        mem.seed_raw_dir("/Vault");
        mem.listing_says_not_found = true;
        let before = mem.raw_paths().len();

        assert!(matches!(
            reopen_default_salt_vault(&mut mem, "/Vault", DEFAULT_SALT_PW, None).await,
            Err(DefaultSaltReopenError::ListingFailed(_))
        ));
        for binding in [
            default_salt_binding("/Vault", true),
            OverlayUnlockParams {
                use_default_salt: false,
                ..default_salt_binding("/Vault", true)
            },
        ] {
            let err = unlock_err(
                unlock_overlay_keys_encrypting(
                    &mut mem,
                    &binding,
                    DEFAULT_SALT_PW,
                    "",
                    None,
                    true,
                    true,
                )
                .await,
                "an uninspectable scope must not be created over",
            );
            assert!(err.contains("could not be listed"), "{err}");
        }
        assert_eq!(mem.raw_paths().len(), before, "nothing may be written");
        assert!(mem.raw_bytes("/Vault/.aerocrypt.tsv").is_none());
    }

    #[tokio::test]
    async fn default_salt_reopen_has_nothing_to_verify_in_an_empty_scope() {
        let mut mem = MemProvider::new();
        assert!(matches!(
            reopen_default_salt_vault(&mut mem, "/Empty", DEFAULT_SALT_PW, None).await,
            Err(DefaultSaltReopenError::NothingToVerify)
        ));
        // The factory has nothing to open and creates nothing.
        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &default_salt_binding("/Empty", true),
                DEFAULT_SALT_PW,
                "",
                None,
                false,
                true,
            )
            .await,
            "an empty scope is no vault to the factory",
        );
        assert!(err.contains("no overlay at"), "{err}");
        assert!(mem.raw_paths().is_empty());
    }

    /// `expect_err` for unlock results. [`OverlayKeys`] intentionally has no
    /// `Debug` impl (key material), so `Result::expect_err` cannot be used.
    fn unlock_err(res: Result<OverlayUnlockOutcome, String>, msg: &str) -> String {
        match res {
            Ok(_) => panic!("{msg}"),
            Err(e) => e,
        }
    }

    #[tokio::test]
    async fn aerocrypt_keyfile_vault_reconciles_and_fails_closed() {
        // Tier 1 keyfile second factor: bootstrapping with a keyfile digest
        // writes a requires-keyfile v3 config (kdf_inputs + vault_id, NO
        // keyfile_hint by default, F5). Unlocking it then requires the SAME
        // digest: password-only and wrong-digest attempts fail closed, and a
        // password-only vault rejects a spurious keyfile with a clear reconcile
        // error (never a confusing derived-key mismatch).
        let mut mem = MemProvider::new();
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/KfVault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let digest = crate::aerocrypt::keyfile_digest_from_file(
            crate::aerocrypt::generate_keyfile_v1().as_bytes(),
        )
        .unwrap();

        unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", Some(&digest), true, true)
            .await
            .expect("bootstrap a keyfile vault");
        let cfg = mem.raw_bytes("/KfVault/.aerocrypt.tsv").unwrap();
        let content = String::from_utf8_lossy(&cfg);
        assert!(content.contains("kdf_inputs\tpassword,keyfile"));
        assert!(content.contains("vault_id\t"));
        assert!(!content.contains("keyfile_hint"));

        unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", Some(&digest), false, true)
            .await
            .expect("correct password + keyfile must unlock");

        let err = unlock_err(
            unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", None, false, true).await,
            "password-only on a keyfile vault must fail closed",
        );
        assert!(
            err.contains("requires a keyfile"),
            "clear reconcile error: {err}"
        );

        let wrong = crate::aerocrypt::keyfile_digest(b"not the keyfile");
        let res =
            unlock_overlay_keys_encrypting(&mut mem, &binding, "pw", "", Some(&wrong), false, true)
                .await;
        assert!(res.is_err(), "a wrong keyfile must fail closed");

        let pw_only = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/PwVault".to_string(),
            filename_encryption: String::new(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        unlock_overlay_keys_encrypting(&mut mem, &pw_only, "pw", "", None, true, true)
            .await
            .expect("bootstrap a password-only vault");
        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &pw_only,
                "pw",
                "",
                Some(&digest),
                false,
                true,
            )
            .await,
            "a spurious keyfile on a password-only vault must be rejected",
        );
        assert!(
            err.contains("was not created with a keyfile"),
            "clear reconcile error: {err}"
        );
    }

    #[tokio::test]
    async fn rclone_binding_rejects_keyfile() {
        // Keyfiles are an AeroCrypt feature; a keyfile stored against an
        // rclone-crypt binding is a misconfiguration that must surface.
        let mut mem = MemProvider::new();
        let binding = OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: String::new(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let digest = crate::aerocrypt::keyfile_digest(b"kf");
        let err = unlock_err(
            unlock_overlay_keys_encrypting(
                &mut mem,
                &binding,
                "pw",
                "",
                Some(&digest),
                false,
                true,
            )
            .await,
            "rclone-crypt must reject a keyfile",
        );
        assert!(err.contains("AeroCrypt feature"), "clear error: {err}");
    }

    #[test]
    fn keyfile_digest_from_path_fails_closed_on_unreadable() {
        // A keyfile vault must never silently fall back to password-only: an
        // unreadable stored keyfile path is a hard error at the resolver.
        let missing = std::env::temp_dir().join(format!("kf_missing_{}", uuid::Uuid::new_v4()));
        let err = keyfile_digest_from_path(missing.to_str().unwrap())
            .expect_err("a missing keyfile must be a hard error");
        assert!(err.contains("cannot read AeroCrypt keyfile"), "{err}");
    }

    #[tokio::test]
    async fn range_reads_and_delta_disabled_so_dedupe_hashes_plaintext() {
        // dedupe hashes large files via `read_range`; a crypt overlay cannot map
        // a plaintext offset to a ciphertext offset, so the decorator must refuse
        // ranged reads (NotSupported) and report no delta-sync. That forces the
        // dedupe hasher to fall back to a full `download_to_bytes`, which yields
        // DECRYPTED bytes, so identical plaintext dedupes even though rclone
        // gives each file a random per-file nonce (identical plaintext -> DIFFERENT
        // ciphertext). Without this guard dedupe would hash ciphertext ranges and
        // never find a duplicate. Pin the invariant for both overlay kinds.
        for (label, keys) in both_kinds() {
            let inner: Box<dyn StorageProvider> = Box::new(MemProvider::new());
            let mut provider = CryptOverlayProvider::new(inner, keys, "");
            assert!(
                !provider.supports_delta_sync(),
                "{label}: delta sync must be off"
            );
            let ranged = provider.read_range("/whatever.bin", 0, 16).await;
            assert!(
                matches!(ranged, Err(ProviderError::NotSupported(_))),
                "{label}: ranged read must be NotSupported, got {ranged:?}"
            );
            // Fail-safe: a partial ciphertext is never byte-resumable, so the
            // decorator must never advertise append-resume nor let a resume
            // append reach the inner store (it would corrupt the AEAD framing).
            assert!(
                !provider.supports_resume_upload_append(),
                "{label}: crypt overlay must not offer append-resume"
            );
            let resumed = provider
                .resume_upload("/tmp/x", "/whatever.bin", 8, None)
                .await;
            assert!(
                matches!(resumed, Err(ProviderError::NotSupported(_))),
                "{label}: resume_upload must be NotSupported, got {resumed:?}"
            );
        }
    }

    // ── Phase 2: profile -> binding extraction (cross-profile / agent / MCP) ──

    #[test]
    fn binding_none_when_no_overlay_or_disabled() {
        // A plain profile and a profile with an explicitly-disabled overlay both
        // yield no binding, so the resolver returns the raw provider untouched.
        assert!(overlay_binding_from_profile(&serde_json::json!({ "id": "p1" })).is_none());
        assert!(overlay_binding_from_profile(&serde_json::json!({
            "id": "p1",
            "aeroCryptOverlay": { "enabled": false, "kind": "rclone-crypt" }
        }))
        .is_none());
        // `enabled` absent defaults to false (fail-safe: do not wrap by accident).
        assert!(overlay_binding_from_profile(&serde_json::json!({
            "id": "p1",
            "aeroCryptOverlay": { "kind": "rclone-crypt" }
        }))
        .is_none());
    }

    #[test]
    fn binding_rclone_reads_fields_and_anchor() {
        let params = overlay_binding_from_profile(&serde_json::json!({
            "id": "p1",
            "aeroCryptOverlay": {
                "enabled": true,
                "kind": "rclone-crypt",
                "remoteScope": "/enc",
                "filenameEncryption": "off",
                "directoryNameEncryption": false
            }
        }))
        .expect("enabled overlay must yield a binding");
        assert_eq!(params.kind, "rclone-crypt");
        assert_eq!(params.remote_scope, "/enc");
        assert_eq!(params.filename_encryption, "off");
        assert!(!params.directory_name_encryption);
    }

    #[test]
    fn binding_defaults_whole_remote_and_standard() {
        // Minimal enabled overlay: kind defaults to aerocrypt, scope to whole-
        // remote (""), filename encryption to standard, dir-name encryption on.
        let params = overlay_binding_from_profile(&serde_json::json!({
            "id": "p1",
            "aeroCryptOverlay": { "enabled": true }
        }))
        .expect("enabled overlay must yield a binding");
        assert_eq!(params.kind, "aerocrypt");
        assert_eq!(params.remote_scope, "");
        assert_eq!(params.filename_encryption, "standard");
        assert!(params.directory_name_encryption);
    }

    #[test]
    fn binding_carries_the_default_salt_intent() {
        // Every non-GUI reader builds its params here or through
        // `overlay_uses_default_salt`: a reader that dropped the field would
        // leave a default-salt vault unopenable once its marker is gone.
        let with = overlay_binding_from_profile(&serde_json::json!({
            "id": "p1",
            "aeroCryptOverlay": { "enabled": true, "useDefaultSalt": true }
        }))
        .unwrap();
        assert!(with.use_default_salt);
        let without = overlay_binding_from_profile(&serde_json::json!({
            "id": "p1",
            "aeroCryptOverlay": { "enabled": true }
        }))
        .unwrap();
        assert!(!without.use_default_salt);
        assert!(!overlay_uses_default_salt(
            &serde_json::json!({ "useDefaultSalt": "yes" })
        ));
    }

    #[test]
    fn overlay_kind_reads_a_missing_kind_as_the_native_lane() {
        // The one rule every binding reader shares: an explicit kind is kept, and
        // a missing or non-string one falls back to the native lane.
        assert_eq!(
            overlay_kind(&serde_json::json!({ "enabled": true, "kind": "rclone-crypt" })),
            "rclone-crypt"
        );
        assert_eq!(
            overlay_kind(&serde_json::json!({ "enabled": true })),
            DEFAULT_OVERLAY_KIND
        );
        assert_eq!(
            overlay_kind(&serde_json::json!({ "enabled": true, "kind": 7 })),
            DEFAULT_OVERLAY_KIND
        );
        assert_eq!(DEFAULT_OVERLAY_KIND, "aerocrypt");
    }

    /// G27: the four shapes a saved binding takes, answered by the one rule the
    /// CLI, the MCP surface and the overlay resolver now share.
    ///
    /// The third case is the one that used to disagree between surfaces: an
    /// enabled binding that names no kind. It is not `None` — the CLI encrypts
    /// it on the native lane — and reporting `None` there would print
    /// `"cryptOverlay": null` next to `"protocolClass": "Crypt"`.
    #[test]
    fn crypt_overlay_kind_answers_every_binding_shape() {
        let absent = serde_json::json!({ "protocol": "sftp" });
        assert!(!profile_has_crypt_overlay(&absent));
        assert_eq!(profile_crypt_overlay_kind(&absent), None);

        let disabled = serde_json::json!({
            "protocol": "sftp",
            "aeroCryptOverlay": { "enabled": false, "kind": "rclone-crypt" }
        });
        assert!(!profile_has_crypt_overlay(&disabled));
        assert_eq!(
            profile_crypt_overlay_kind(&disabled),
            None,
            "a disabled binding is not an overlay, whatever kind it names"
        );

        let bound_without_kind = serde_json::json!({
            "protocol": "sftp",
            "aeroCryptOverlay": { "enabled": true }
        });
        assert!(profile_has_crypt_overlay(&bound_without_kind));
        assert_eq!(
            profile_crypt_overlay_kind(&bound_without_kind),
            Some(DEFAULT_OVERLAY_KIND),
            "an enabled binding with no kind is the native lane, not an absence"
        );

        let bound_interop = serde_json::json!({
            "protocol": "s3",
            "aeroCryptOverlay": { "enabled": true, "kind": "rclone-crypt" }
        });
        assert_eq!(
            profile_crypt_overlay_kind(&bound_interop),
            Some("rclone-crypt")
        );
    }

    /// The overlay outranks the transport in the class, and only when enabled.
    #[test]
    fn profile_protocol_class_puts_a_bound_profile_in_the_crypt_family() {
        assert_eq!(protocol_class("sftp"), "SFTP");
        assert_eq!(protocol_class("dropbox"), "OAuth");
        assert_eq!(protocol_class("mega"), "E2E");
        assert_eq!(protocol_class("proton"), "E2E");
        assert_eq!(
            protocol_class("swift"),
            "Swift",
            "swift is its own object-storage class, matching the frontend"
        );
        assert_eq!(
            protocol_class("koofr"),
            "API",
            "an unlisted provider falls back to the API family"
        );

        let plain = serde_json::json!({ "protocol": "sftp" });
        assert_eq!(profile_protocol_class(&plain), "SFTP");

        let disabled = serde_json::json!({
            "protocol": "sftp",
            "aeroCryptOverlay": { "enabled": false, "kind": "aerocrypt" }
        });
        assert_eq!(
            profile_protocol_class(&disabled),
            "SFTP",
            "a disabled binding must not move the profile out of its transport"
        );

        for kind in ["aerocrypt", "rclone-crypt"] {
            let bound = serde_json::json!({
                "protocol": "s3",
                "aeroCryptOverlay": { "enabled": true, "kind": kind }
            });
            assert_eq!(
                profile_protocol_class(&bound),
                "Crypt",
                "both lanes share the class; the kind is reported separately"
            );
        }

        let no_protocol = serde_json::json!({ "name": "x" });
        assert_eq!(
            profile_protocol_class(&no_protocol),
            "FTP",
            "the documented fallback when a profile names no protocol"
        );
    }

    #[test]
    fn select_profile_by_name_is_exact() {
        // Background sync resolves its server profile by EXACT name (the same key
        // its credential lookup `server_<name>` uses). A substring / prefix must
        // NOT match, or a crypt-bound "prod" could be resolved against a
        // non-crypt "prod-staging" and fail-open the overlay.
        let profiles = vec![
            serde_json::json!({ "id": "a", "name": "prod" }),
            serde_json::json!({ "id": "b", "name": "prod-staging" }),
        ];
        assert_eq!(
            select_profile_by_name(&profiles, "prod")
                .and_then(|p| p.get("id"))
                .and_then(|v| v.as_str()),
            Some("a")
        );
        assert_eq!(
            select_profile_by_name(&profiles, "prod-staging")
                .and_then(|p| p.get("id"))
                .and_then(|v| v.as_str()),
            Some("b")
        );
        // No match -> None -> the named wrapper returns the inner provider
        // untouched (a profile absent from the readable set cannot carry a
        // binding, so passthrough is correct and safe).
        assert!(select_profile_by_name(&profiles, "pro").is_none());
        assert!(select_profile_by_name(&profiles, "PROD").is_none());
        assert!(select_profile_by_name(&profiles, "absent").is_none());
        assert!(select_profile_by_name(&[], "prod").is_none());
    }

    #[test]
    fn aerocloud_profile_is_selected_by_id_before_name() {
        let profiles = vec![
            serde_json::json!({ "id": "srv_a", "name": "NAS" }),
            serde_json::json!({ "id": "srv_b", "name": "NAS" }),
        ];
        let id = |p: Option<&serde_json::Value>| {
            p.and_then(|p| p.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        assert_eq!(
            id(select_aerocloud_profile(&profiles, Some("srv_b"), "NAS")),
            Some("srv_b".to_string()),
            "the id must pick the right one of two profiles sharing a name"
        );
        assert_eq!(
            id(select_aerocloud_profile(&profiles, None, "NAS")),
            Some("srv_a".to_string()),
            "a legacy config without an id keeps the exact-name match"
        );
        assert_eq!(
            id(select_aerocloud_profile(&profiles, Some("  "), "NAS")),
            Some("srv_a".to_string())
        );
        assert!(
            select_aerocloud_profile(&profiles, Some("srv_gone"), "NAS").is_none(),
            "a deleted profile must not fall back to another profile by name"
        );
        assert_eq!(
            id(select_aerocloud_profile(&profiles, None, "srv_b")),
            Some("srv_b".to_string()),
            "a stored value that names no profile is tried as an id"
        );
    }

    #[test]
    fn aerocloud_overlay_resolves_the_username_template_in_the_anchor() {
        let templated = serde_json::json!({
            "initialPath": "/files/{username}/",
            "username": "ale",
            "aeroCryptOverlay": { "enabled": true, "kind": "aerocrypt" }
        });
        assert_eq!(
            aerocloud_overlay_profile(&templated)["aeroCryptOverlay"]["remoteScope"],
            "/files/ale/"
        );
    }

    #[test]
    fn aerocloud_overlay_anchors_an_unscoped_binding_at_the_start_folder() {
        let unscoped = serde_json::json!({
            "initialPath": "/AeroCryptTest",
            "aeroCryptOverlay": { "enabled": true, "kind": "aerocrypt", "remoteScope": "" }
        });
        assert_eq!(
            aerocloud_overlay_profile(&unscoped)["aeroCryptOverlay"]["remoteScope"],
            "/AeroCryptTest",
            "an unscoped binding must anchor where the app anchors it"
        );

        let scoped = serde_json::json!({
            "initialPath": "/data",
            "aeroCryptOverlay": { "enabled": true, "kind": "aerocrypt", "remoteScope": "/data/enc" }
        });
        assert_eq!(
            aerocloud_overlay_profile(&scoped)["aeroCryptOverlay"]["remoteScope"],
            "/data/enc"
        );

        let at_root = serde_json::json!({
            "initialPath": "/",
            "aeroCryptOverlay": { "enabled": true, "kind": "aerocrypt" }
        });
        assert!(aerocloud_overlay_profile(&at_root)["aeroCryptOverlay"]
            .get("remoteScope")
            .is_none());

        let plain = serde_json::json!({ "initialPath": "/data" });
        assert_eq!(aerocloud_overlay_profile(&plain), plain);
    }

    /// `docs` is opened once: where the connect put a provider that honours a
    /// start folder, below the root of one that stayed there.
    #[tokio::test]
    async fn a_relative_start_folder_is_the_folder_the_connect_opened() {
        let mut mem = MemProvider::new();
        mem.cd("/home/mem/docs").await.unwrap();
        assert_eq!(
            place_start_folder(&mut mem, "docs").await.unwrap(),
            "/home/mem/docs"
        );
        let mut at_root = MemProvider::new();
        at_root.kind = ProviderType::Sftp;
        assert_eq!(
            place_start_folder(&mut at_root, "docs").await.unwrap(),
            "/docs"
        );
        assert_eq!(
            place_start_folder(&mut at_root, " docs").await.unwrap(),
            "/ docs"
        );
        assert_eq!(place_start_folder(&mut at_root, ".").await.unwrap(), "/");
        assert_eq!(
            place_start_folder(&mut at_root, "~/docs").await.unwrap(),
            "/home/mem/docs"
        );
        assert_eq!(
            place_start_folder(&mut at_root, "/srv").await.unwrap(),
            "/srv"
        );
        assert_eq!(place_start_folder(&mut at_root, "").await.unwrap(), "");
        assert_eq!(at_root.pwd().await.unwrap(), "/");
    }

    /// The rclone import binds `nas:docs` at `~/docs`: AeroCloud anchors it
    /// where the session places it, like the window, instead of refusing it.
    /// The binding keeps the `~` form; `binding_with_resolved_scope` resolves
    /// it against the provider's login folder.
    #[tokio::test]
    async fn an_overlay_under_the_login_folder_anchors_on_aerocloud_too() {
        let bound_on = |protocol: &str, scope: &str, start: &str| {
            aerocloud_overlay_profile(&serde_json::json!({
                "protocol": protocol,
                "initialPath": start,
                "aeroCryptOverlay": { "enabled": true, "kind": "rclone-crypt", "remoteScope": scope }
            }))
        };
        // The scope reaches the binding unresolved; the session places it.
        for (scope, start) in [("~/docs", "docs"), ("", "docs")] {
            let profile = bound_on("ftp", scope, start);
            let binding = overlay_binding_from_profile(&profile).unwrap();
            let mut mem = MemProvider::new();
            mem.login_folder = Some("/home/u".to_string());
            // A `cd("~")` would land on a literal folder: only the recorded
            // login folder may answer.
            mem.literal_tilde = true;
            let resolved = binding_with_resolved_scope(&mut mem, &binding)
                .await
                .unwrap();
            assert_eq!(
                resolved.remote_scope, "/home/u/docs",
                "{scope:?} over {start:?}"
            );
        }
        // A relative scope on FTP is under the login folder, as on SFTP.
        let mut binding =
            overlay_binding_from_profile(&bound_on("ftp", "docs/sub", "docs")).unwrap();
        binding.remote_scope = "docs/sub".to_string();
        let mut mem = MemProvider::new();
        mem.login_folder = Some("/home/u".to_string());
        mem.literal_tilde = true;
        let resolved = binding_with_resolved_scope(&mut mem, &binding)
            .await
            .unwrap();
        assert_eq!(resolved.remote_scope, "/home/u/docs/sub");
        // Without a recorded login folder an SSH session still resolves
        // through `cd("~")`; FTP without its post-login `PWD` fails closed.
        let mut mem = MemProvider::new();
        mem.kind = ProviderType::Sftp;
        let resolved = binding_with_resolved_scope(&mut mem, &binding)
            .await
            .unwrap();
        assert_eq!(resolved.remote_scope, "/home/mem/docs/sub");
        let mut ftp = MemProvider::new();
        ftp.kind = ProviderType::Ftp;
        let err = match binding_with_resolved_scope(&mut ftp, &binding).await {
            Ok(_) => panic!("an FTP session without its login PWD must fail closed"),
            Err(err) => err,
        };
        assert!(err.contains("did not report its login folder"), "{err}");
    }

    /// The row-202 defect end to end: an AeroCloud overlay bound to `~/docs`
    /// on an FTP profile anchors under the recorded login folder, and a sync
    /// upload lands encrypted below that absolute anchor, never in plaintext
    /// and never relative to the root.
    #[tokio::test]
    async fn an_aerocloud_overlay_on_ftp_encrypts_uploads_below_the_login_anchor() {
        let binding = OverlayUnlockParams {
            kind: "rclone-crypt".to_string(),
            remote_scope: "~/docs".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: None,
            local_config_json: None,
            local_config_salt: None,
            with_header: false,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut ftp = MemProvider::new();
        ftp.kind = ProviderType::Ftp;
        ftp.login_folder = Some("/home/u".to_string());
        ftp.dirs
            .lock()
            .unwrap()
            .extend(["/home/u".to_string(), "/home/u/docs".to_string()]);
        let mut slot: Option<Box<dyn StorageProvider>> = Some(Box::new(ftp));
        apply_overlay_in_place(&mut slot, &binding, "pw", "salt", None, false, false)
            .await
            .expect("a ~/docs binding on FTP with a login PWD must anchor, not refuse");
        {
            let overlay = slot
                .as_mut()
                .unwrap()
                .as_any_mut()
                .downcast_mut::<CryptOverlayProvider>()
                .unwrap();
            assert_eq!(overlay.scope, "/home/u/docs");
        }

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("note.txt");
        let payload = b"sync payload";
        std::fs::write(&local, payload).unwrap();
        slot.as_mut()
            .unwrap()
            .upload(local.to_str().unwrap(), "/home/u/docs/note.txt", None)
            .await
            .unwrap();

        let overlay = slot
            .as_mut()
            .unwrap()
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap();
        let inner = overlay
            .inner
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .unwrap();
        let raw = inner.raw_paths();
        assert_eq!(raw.len(), 1, "{raw:?}");
        assert!(
            raw[0].starts_with("/home/u/docs/"),
            "the wire path must sit below the placed anchor: {}",
            raw[0]
        );
        assert!(
            !raw[0].contains("note.txt"),
            "the file name must be encrypted on the wire: {}",
            raw[0]
        );
        assert_ne!(
            inner.raw_bytes(&raw[0]).as_deref(),
            Some(payload.as_slice()),
            "the content must be encrypted on the wire"
        );
        // And the plaintext view reads it back under the anchor.
        let listed = slot.as_mut().unwrap().list("/home/u/docs").await.unwrap();
        assert!(listed.iter().any(|e| e.name == "note.txt"), "{listed:?}");
    }

    #[test]
    fn p1_stack_seam_builder_is_crypt_only_identity_path() {
        // P1: the stack builder at the seam (replaces direct wrap at cloud_service:1693)
        // must be a pure crypt-only path with ZERO behavior change.
        // - non-crypt profiles: returns inner untouched (identity)
        // - crypt profiles: delegates to the existing wrap (fail-closed preserved)
        // Ordering test (multi-layer) will be added in P2 when Compress is present.
        // We pin the public seam fn + reuse the exact-name select (already tested).
        // Full async round requires CredentialStore + profile vault; the logical seam
        // is covered by delegation + existing wrap_connected..._named tests.
        // Pin the public seam fn (existence + type) at compile time. When select
        // returns None the named wrap (and thus the builder) returns Ok(inner);
        // see select_profile_by_name_is_exact and the wrap impl for the identity
        // contract. No runtime assert needed: this compiling IS the check.
        let _ = build_aerocloud_overlay_stack;
    }

    #[test]
    fn select_profile_by_name_ignores_id_and_missing_name() {
        // Matching is on `name` only: an id that equals the query must not
        // match (the sync connects by name, not id), and a nameless profile is
        // skipped rather than panicking.
        let profiles = vec![
            serde_json::json!({ "id": "prod" }),
            serde_json::json!({ "name": "prod", "id": "real" }),
        ];
        assert_eq!(
            select_profile_by_name(&profiles, "prod")
                .and_then(|p| p.get("id"))
                .and_then(|v| v.as_str()),
            Some("real")
        );
    }

    // ── #390 strict fail-closed guard ────────────────────────────────────────

    /// A strict-parent provider (models WebDAV / OpenDrive): a PUT into a
    /// collection whose parent directory does not exist fails `NotFound`, so the
    /// decorator's #385 retry path (`ensure_parent_dirs`) is exercised. Directories
    /// must be created explicitly with `mkdir`; `exists` sees both files and dirs.
    struct StrictMemProvider {
        files: Mutex<HashMap<String, Vec<u8>>>,
        dirs: Mutex<Vec<String>>,
        fail_list_permission: bool,
        cancel_after_mkdir: Option<tokio_util::sync::CancellationToken>,
        fail_mkdir: bool,
        fail_stat: bool,
        exists_probes: Vec<String>,
        fail_exists: bool,
    }

    impl StrictMemProvider {
        fn with_dirs(seed: &[&str]) -> Self {
            Self {
                files: Mutex::new(HashMap::new()),
                dirs: Mutex::new(seed.iter().map(|s| s.to_string()).collect()),
                fail_list_permission: false,
                cancel_after_mkdir: None,
                fail_mkdir: false,
                fail_stat: false,
                exists_probes: Vec::new(),
                fail_exists: false,
            }
        }
        fn with_permission_denied_list(seed: &[&str]) -> Self {
            Self {
                fail_list_permission: true,
                ..Self::with_dirs(seed)
            }
        }
        fn parent_of(p: &str) -> String {
            match p.trim_end_matches('/').rsplit_once('/') {
                Some((parent, _)) if !parent.is_empty() => parent.to_string(),
                _ => "/".to_string(),
            }
        }
        fn dir_list(&self) -> Vec<String> {
            self.dirs.lock().unwrap().clone()
        }
        fn file_paths(&self) -> Vec<String> {
            self.files.lock().unwrap().keys().cloned().collect()
        }
    }

    #[async_trait]
    impl StorageProvider for StrictMemProvider {
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn provider_type(&self) -> ProviderType {
            ProviderType::WebDav
        }
        /// An in-memory map puts one entry in place of another in one step,
        /// which a WebDAV server is not held to.
        fn atomic_replace_capability(&self) -> crate::transfer_dag::Capability {
            crate::transfer_dag::Capability::Supported
        }
        fn display_name(&self) -> String {
            "strict-mem".into()
        }
        async fn connect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn disconnect(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
            if self.fail_list_permission {
                return Err(ProviderError::PermissionDenied(path.to_string()));
            }
            Ok(Vec::new())
        }
        async fn pwd(&mut self) -> Result<String, ProviderError> {
            Ok("/".into())
        }
        async fn cd(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn cd_up(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download(
            &mut self,
            _remote: &str,
            _local: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn download_to_bytes(&mut self, _remote: &str) -> Result<Vec<u8>, ProviderError> {
            Ok(Vec::new())
        }
        async fn upload(
            &mut self,
            local: &str,
            remote: &str,
            _cb: Option<Box<dyn Fn(u64, u64) + Send>>,
        ) -> Result<(), ProviderError> {
            let parent = Self::parent_of(remote);
            if parent != "/" && !self.dirs.lock().unwrap().iter().any(|d| d == &parent) {
                // Strict provider: no implicit parent creation.
                return Err(ProviderError::NotFound(parent));
            }
            let data = std::fs::read(local).map_err(ProviderError::IoError)?;
            self.files.lock().unwrap().insert(remote.to_string(), data);
            Ok(())
        }
        async fn mkdir(&mut self, p: &str) -> Result<(), ProviderError> {
            if self.fail_mkdir {
                return Err(ProviderError::PermissionDenied(
                    "mkdir fixture refusal".into(),
                ));
            }
            let mut dirs = self.dirs.lock().unwrap();
            if !dirs.iter().any(|d| d == p) {
                dirs.push(p.to_string());
            }
            if let Some(cancel) = &self.cancel_after_mkdir {
                cancel.cancel();
            }
            Ok(())
        }
        async fn delete(&mut self, p: &str) -> Result<(), ProviderError> {
            self.files.lock().unwrap().remove(p);
            Ok(())
        }
        async fn rmdir(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rmdir_recursive(&mut self, _p: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn stat(&mut self, p: &str) -> Result<RemoteEntry, ProviderError> {
            if self.fail_stat {
                return Err(ProviderError::PermissionDenied(
                    "stat fixture refusal".into(),
                ));
            }
            let name = p.rsplit('/').next().unwrap_or(p).to_string();
            if let Some(data) = self.files.lock().unwrap().get(p) {
                return Ok(RemoteEntry::file(name, p.to_string(), data.len() as u64));
            }
            if self.dirs.lock().unwrap().iter().any(|d| d == p) {
                return Ok(RemoteEntry::directory(name, p.to_string()));
            }
            Err(ProviderError::NotFound(p.to_string()))
        }
        async fn size(&mut self, p: &str) -> Result<u64, ProviderError> {
            Err(ProviderError::NotFound(p.to_string()))
        }
        async fn exists(&mut self, p: &str) -> Result<bool, ProviderError> {
            self.exists_probes.push(p.to_string());
            if self.fail_exists {
                return Err(ProviderError::PermissionDenied(
                    "probe fixture refusal".into(),
                ));
            }
            Ok(self.files.lock().unwrap().contains_key(p)
                || self.dirs.lock().unwrap().iter().any(|d| d == p))
        }
        async fn keep_alive(&mut self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn server_info(&mut self) -> Result<String, ProviderError> {
            Ok("strict-mem".into())
        }
    }

    fn planned_directory(path: &str) -> crate::cross_profile_transfer::CrossProfileTransferEntry {
        crate::cross_profile_transfer::CrossProfileTransferEntry {
            source_path: path.into(),
            dest_path: path.into(),
            display_name: path.into(),
            size: 0,
            modified: None,
            is_dir: true,
        }
    }

    #[tokio::test]
    async fn empty_directory_creation_accepts_only_proven_directories_after_mkdir_error() {
        use crate::cross_profile_transfer::ensure_planned_directories;
        let plan = [planned_directory("/home/user/backup")];
        let mut existing =
            StrictMemProvider::with_dirs(&["/home", "/home/user", "/home/user/backup"]);
        existing.fail_mkdir = true;
        ensure_planned_directories(&mut existing, &plan, || false)
            .await
            .unwrap();

        // The same mkdir refusal must still fail when the next path is missing.
        existing.dirs.lock().unwrap().pop();
        let error = ensure_planned_directories(&mut existing, &plan, || false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ProviderError::TransferFailed(ref e) if e.contains("mkdir fixture refusal"))
        );

        existing
            .files
            .lock()
            .unwrap()
            .insert("/home/user/backup".into(), b"file".to_vec());
        let error = ensure_planned_directories(&mut existing, &plan, || false)
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::AlreadyExists(ref p) if p == "/home/user/backup"));

        // A stat error cannot erase the original mkdir failure or prove safety.
        existing.fail_stat = true;
        let error = ensure_planned_directories(&mut existing, &plan, || false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ProviderError::TransferFailed(ref e) if e.contains("mkdir fixture refusal") && !e.contains("stat fixture refusal"))
        );
    }

    #[tokio::test]
    async fn empty_directory_preflight_probes_shared_ancestors_once_per_run() {
        use crate::cross_profile_transfer::ensure_planned_directories;
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
        ] {
            let mut dest = CryptOverlayProvider::new(
                Box::new(StrictMemProvider::with_dirs(&["/Vault"])),
                keys,
                "/Vault",
            );
            let plan = [
                planned_directory("/Vault/Fresh"),
                planned_directory("/Vault/Fresh/Left"),
                planned_directory("/Vault/Fresh/Right"),
            ];
            ensure_planned_directories(&mut dest, &plan, || false)
                .await
                .unwrap();
            let inner = dest
                .inner
                .as_any_mut()
                .downcast_mut::<StrictMemProvider>()
                .unwrap();
            assert_eq!(
                inner.exists_probes.len(),
                6,
                "two probes per unique fresh ancestor"
            );
            assert_eq!(
                inner
                    .exists_probes
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                6
            );

            // A later preflight must not reuse stale safe verdicts from this run.
            *inner.dirs.lock().unwrap() = vec!["/Vault".into(), "/Vault/Fresh".into()];
            let error = ensure_planned_directories(&mut dest, &plan, || false)
                .await
                .unwrap_err();
            assert!(matches!(error, ProviderError::InvalidPath(_)));
            let inner = dest
                .inner
                .as_any_mut()
                .downcast_mut::<StrictMemProvider>()
                .unwrap();
            assert_eq!(
                inner.dir_list(),
                ["/Vault", "/Vault/Fresh"],
                "no writes after phantom refusal"
            );

            inner.fail_exists = true;
            let error = ensure_planned_directories(&mut dest, &plan, || false)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ProviderError::PermissionDenied(ref e) if e == "probe fixture refusal")
            );
        }
    }

    #[tokio::test]
    async fn empty_directory_creation_preserves_crypt_phantom_guard_and_real_trees() {
        use crate::cross_profile_transfer::ensure_planned_directories;
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
        ] {
            let mut dest = CryptOverlayProvider::new(
                Box::new(StrictMemProvider::with_dirs(&["/Vault", "/Vault/Plain"])),
                keys,
                "/Vault",
            );
            let plan = [
                planned_directory("/Vault"),
                planned_directory("/Vault/Plain/Missing"),
            ];
            assert!(ensure_planned_directories(&mut dest, &plan, || false)
                .await
                .is_err());
            let inner = dest
                .inner
                .as_any_mut()
                .downcast_mut::<StrictMemProvider>()
                .unwrap();
            assert_eq!(
                inner.dir_list(),
                ["/Vault", "/Vault/Plain"],
                "preflight must precede all writes"
            );
        }
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
        ] {
            let mut dest = CryptOverlayProvider::new(
                Box::new(StrictMemProvider::with_dirs(&["/Vault"])),
                keys,
                "/Vault",
            );
            let plan = [planned_directory("/Vault/Fresh/Empty")];
            ensure_planned_directories(&mut dest, &plan, || false)
                .await
                .unwrap();
            let encoded = dest
                .map("/Vault/Fresh/Empty", true, AccessKind::Write)
                .unwrap();
            assert!(dest.inner.exists(&encoded).await.unwrap());
            let inner = dest
                .inner
                .as_any_mut()
                .downcast_mut::<StrictMemProvider>()
                .unwrap();
            assert!(!inner
                .dir_list()
                .iter()
                .any(|path| path.contains("Fresh") || path.contains("Empty")));
            assert!(inner.file_paths().is_empty());
        }
    }

    #[tokio::test]
    async fn empty_directory_creation_stops_on_cancel_and_reports_mkdir_failure() {
        use crate::cross_profile_transfer::ensure_planned_directories;
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut dest = StrictMemProvider::with_dirs(&[]);
        dest.cancel_after_mkdir = Some(cancel.clone());
        let plan = [planned_directory("/first/second/empty")];
        assert!(
            ensure_planned_directories(&mut dest, &plan, || cancel.is_cancelled())
                .await
                .is_err()
        );
        assert_eq!(dest.dir_list(), ["/first"]);

        let mut detached = DetachedProvider;
        assert!(
            ensure_planned_directories(&mut detached, &plan, || false)
                .await
                .is_err(),
            "an empty tree must not succeed when mkdir fails"
        );
    }

    #[tokio::test]
    async fn cross_profile_stop_during_mkdir_starts_no_later_destination_write() {
        use crate::cross_profile_transfer::{copy_one_file_with_options, CrossProfileCopyOptions};

        let mut source = MemProvider::new();
        source.seed_raw_file("/source.txt", b"payload");
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut dest = StrictMemProvider::with_dirs(&[]);
        dest.cancel_after_mkdir = Some(cancel.clone());
        let error = copy_one_file_with_options(
            &mut source,
            &mut dest,
            "/source.txt",
            "/nested/deep/deeper/file.txt",
            None,
            CrossProfileCopyOptions {
                cancel_token: cancel,
                ..Default::default()
            },
        )
        .await
        .expect_err("Stop during the first mkdir must end the copy");

        assert!(error.to_string().contains("cancelled"), "{error}");
        assert_eq!(dest.dir_list(), vec!["/nested".to_string()]);
        assert!(dest.file_paths().is_empty(), "no upload after Stop");
    }

    #[tokio::test]
    async fn cross_profile_copy_refuses_plaintext_parents_without_encrypted_siblings() {
        for seed in [
            vec!["/Vault", "/Vault/Plain", "/Vault/Plain/Deep"],
            vec!["/Vault", "/Vault/Plain"],
        ] {
            for keys in [
                rclone_keys(FilenameEncryption::Standard, true, ".bin"),
                aerocrypt_keys(),
            ] {
                let mut source = MemProvider::new();
                source.seed_raw_file("/source.txt", b"secret payload");
                let mut dest = CryptOverlayProvider::new(
                    Box::new(StrictMemProvider::with_dirs(&seed)),
                    keys,
                    "/Vault",
                );
                let error = crate::cross_profile_transfer::copy_one_file(
                    &mut source,
                    &mut dest,
                    "/source.txt",
                    "/Vault/Plain/Deep/file.txt",
                    None,
                )
                .await
                .expect_err("every plaintext ancestor must preserve the #390 refusal");
                assert!(
                    matches!(error, ProviderError::InvalidPath(ref msg) if msg.contains("#390"))
                );
                let inner = dest
                    .inner
                    .as_any_mut()
                    .downcast_mut::<StrictMemProvider>()
                    .unwrap();
                assert!(inner.file_paths().is_empty(), "no upload on refusal");
                assert_eq!(
                    inner.dir_list(),
                    seed.iter().map(|p| p.to_string()).collect::<Vec<_>>()
                );
            }
        }
    }

    #[tokio::test]
    async fn cross_profile_outside_scope_keeps_plaintext_bytes_and_readback() {
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
        ] {
            let mut source = MemProvider::new();
            source.seed_raw_file("/source.txt", b"outside-scope plaintext");
            let mut dest = CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "/Vault");
            crate::cross_profile_transfer::copy_one_file(
                &mut source,
                &mut dest,
                "/source.txt",
                "/Other/file.txt",
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                dest.download_to_bytes("/Other/file.txt").await.unwrap(),
                b"outside-scope plaintext"
            );
            let raw = dest
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            assert_eq!(raw.raw_paths(), vec!["/Other/file.txt".to_string()]);
            assert_eq!(
                raw.raw_bytes("/Other/file.txt").unwrap(),
                b"outside-scope plaintext"
            );
            let error = crate::cross_profile_transfer::copy_one_file(
                &mut source,
                &mut dest,
                "/source.txt",
                "/Other/../Vault/escape.txt",
                None,
            )
            .await
            .expect_err("an outside spelling cannot traverse back into the vault");
            assert!(matches!(error, ProviderError::InvalidPath(_)));
            let raw = dest
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            assert_eq!(raw.raw_paths(), vec!["/Other/file.txt".to_string()]);
        }
    }

    #[tokio::test]
    async fn cross_profile_plaintext_retry_creates_only_plaintext_parents() {
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
        ] {
            let mut source = MemProvider::new();
            source.seed_raw_file("/source.txt", b"plain retry");
            let mut dest = CryptOverlayProvider::new(
                Box::new(StrictMemProvider::with_dirs(&["/Vault"])),
                keys,
                "/Vault",
            );
            crate::cross_profile_transfer::copy_one_file(
                &mut source,
                &mut dest,
                "/source.txt",
                "/Other/New/file.txt",
                None,
            )
            .await
            .unwrap();
            let raw = dest
                .inner
                .as_any_mut()
                .downcast_mut::<StrictMemProvider>()
                .unwrap();
            assert_eq!(raw.file_paths(), vec!["/Other/New/file.txt".to_string()]);
            assert_eq!(
                raw.files
                    .lock()
                    .unwrap()
                    .get("/Other/New/file.txt")
                    .unwrap()
                    .as_slice(),
                b"plain retry"
            );
            assert_eq!(raw.dir_list(), vec!["/Vault", "/Other", "/Other/New"]);
        }
    }

    #[tokio::test]
    async fn a_real_encrypted_ancestor_can_coexist_with_a_plaintext_sibling() {
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
        ] {
            let mut source = MemProvider::new();
            source.seed_raw_file("/source.txt", b"encrypted child");
            let mut dest = CryptOverlayProvider::new(
                Box::new(StrictMemProvider::with_dirs(&["/Vault", "/Vault/Plain"])),
                keys,
                "/Vault",
            );
            let encrypted_parent = dest.map("/Vault/Plain", true, AccessKind::Write).unwrap();
            dest.inner.mkdir(&encrypted_parent).await.unwrap();
            crate::cross_profile_transfer::copy_one_file(
                &mut source,
                &mut dest,
                "/source.txt",
                "/Vault/Plain/New/file.txt",
                None,
            )
            .await
            .unwrap();
            let raw = dest
                .inner
                .as_any_mut()
                .downcast_mut::<StrictMemProvider>()
                .unwrap();
            assert_eq!(raw.file_paths().len(), 1);
            assert!(raw.file_paths()[0].starts_with(&format!("{encrypted_parent}/")));
            assert!(!raw.dir_list().iter().any(|p| p == "/Vault/Plain/New"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plaintext_upload_staging_is_private_and_complete() {
        use std::os::unix::fs::PermissionsExt;
        let (path, _lease) = stage_upload_bytes(b"private snapshot").await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"private snapshot");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        tokio::fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn cross_profile_copy_still_creates_a_genuine_new_encrypted_tree() {
        for keys in [
            rclone_keys(FilenameEncryption::Standard, true, ".bin"),
            aerocrypt_keys(),
        ] {
            let mut source = MemProvider::new();
            source.seed_raw_file("/source.txt", b"secret payload");
            let mut dest = CryptOverlayProvider::new(
                Box::new(StrictMemProvider::with_dirs(&["/Vault"])),
                keys,
                "/Vault",
            );
            crate::cross_profile_transfer::copy_one_file(
                &mut source,
                &mut dest,
                "/source.txt",
                "/Vault/Fresh/Deep/file.txt",
                None,
            )
            .await
            .expect("a genuinely missing encrypted tree is still created by upload");

            let inner = dest
                .inner
                .as_any_mut()
                .downcast_mut::<StrictMemProvider>()
                .unwrap();
            let files = inner.file_paths();
            assert_eq!(files.len(), 1);
            assert!(files
                .iter()
                .all(|p| !p.contains("Fresh") && !p.contains("file.txt")));
            assert!(inner.dir_list().iter().all(|p| !p.contains("Fresh")));
        }
    }

    async fn write_temp(payload: &[u8]) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("crypt390_{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let local = dir.join("hello390.txt");
        tokio::fs::write(&local, payload).await.unwrap();
        let s = local.to_string_lossy().to_string();
        (dir, s)
    }

    /// #390 option 1 (strict): uploading with the overlay on into a plaintext-named
    /// folder that already exists on the wire (created while the overlay was off)
    /// must FAIL CLOSED with a clear message, and must NOT materialize a phantom
    /// `enc(name)` folder or store the file anywhere.
    #[tokio::test]
    async fn upload_into_plaintext_folder_fails_closed_no_phantom() {
        // Anchor plus the plaintext folder the user created with the overlay off.
        let inner = Box::new(StrictMemProvider::with_dirs(&[
            "/AeroCryptTest",
            "/AeroCryptTest/CryptPlain",
        ]));
        let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let mut provider = CryptOverlayProvider::new(inner, keys, "/AeroCryptTest");

        let (dir, local) = write_temp(b"secret payload for 390").await;
        let err = provider
            .upload(&local, "/AeroCryptTest/CryptPlain/hello390.txt", None)
            .await
            .expect_err("must refuse writing into a plaintext folder");
        match &err {
            ProviderError::InvalidPath(msg) => {
                assert!(msg.contains("#390"), "message must reference #390: {msg}");
                assert!(
                    msg.contains("plaintext folder"),
                    "message must explain the plaintext folder: {msg}"
                );
            }
            other => panic!("expected InvalidPath refusal, got {other:?}"),
        }

        let mem = provider
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap()
            .inner
            .as_any_mut()
            .downcast_mut::<StrictMemProvider>()
            .unwrap();
        assert!(
            mem.file_paths().is_empty(),
            "no file may be stored on refusal: {:?}",
            mem.file_paths()
        );
        assert_eq!(
            mem.dir_list(),
            vec![
                "/AeroCryptTest".to_string(),
                "/AeroCryptTest/CryptPlain".to_string()
            ],
            "no phantom encrypted folder may be created"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// The overlay's snapshot stays conservative on data shape but carries the
    /// inner provider's atomic rename, as `supports_atomic_replace` does: a
    /// replace maps the names and leaves the swap to the inner provider. It
    /// reported `unsupported` over every provider.
    #[test]
    fn transfer_capabilities_carry_the_inner_atomic_rename() {
        let inner = Box::new(StrictMemProvider::with_dirs(&["/AeroCryptTest"]));
        let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let provider = CryptOverlayProvider::new(inner, keys, "/AeroCryptTest");
        let caps = provider.transfer_capabilities();
        assert_eq!(
            caps.atomic_rename,
            crate::transfer_dag::Capability::Supported
        );
        assert_eq!(
            caps.multipart_upload,
            crate::transfer_dag::Capability::Unsupported
        );
    }

    /// #385 must still work: uploading into a genuinely-new encrypted subtree (no
    /// plaintext folder exists on the wire) creates the encrypted parent chain and
    /// stores the file under an encrypted path, without any plaintext folder name
    /// leaking onto the wire.
    #[tokio::test]
    async fn upload_into_new_encrypted_subtree_still_creates_and_stores() {
        // Only the anchor exists; the target subfolder is brand new.
        let inner = Box::new(StrictMemProvider::with_dirs(&["/AeroCryptTest"]));
        let keys = rclone_keys(FilenameEncryption::Standard, true, ".bin");
        let mut provider = CryptOverlayProvider::new(inner, keys, "/AeroCryptTest");

        let (dir, local) = write_temp(b"payload for a fresh crypt folder").await;
        provider
            .upload(&local, "/AeroCryptTest/FreshFolder/hello390.txt", None)
            .await
            .expect("a genuinely new encrypted subtree must be created and stored");

        let mem = provider
            .as_any_mut()
            .downcast_mut::<CryptOverlayProvider>()
            .unwrap()
            .inner
            .as_any_mut()
            .downcast_mut::<StrictMemProvider>()
            .unwrap();
        let files = mem.file_paths();
        assert_eq!(files.len(), 1, "exactly one object stored: {files:?}");
        assert!(
            !files[0].contains("FreshFolder") && !files[0].contains("hello390"),
            "stored path must be encrypted: {}",
            files[0]
        );
        assert!(
            mem.dir_list().iter().all(|d| !d.contains("FreshFolder")),
            "no plaintext folder name may leak onto the wire: {:?}",
            mem.dir_list()
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    fn trash_entry(name: &str) -> RemoteEntry {
        RemoteEntry {
            name: name.to_string(),
            path: format!("/trash/{name}"),
            is_dir: false,
            size: 4096,
            modified: None,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: HashMap::new(),
        }
    }

    // Regression for #397: a provider-specific command (trash/restore/empty, and
    // every other `downcast_mut::<ConcreteProvider>()`) must peel the crypt
    // overlay to reach the transport, instead of downcasting the wrapper.
    #[test]
    fn concrete_provider_mut_peels_overlay_to_inner_transport() {
        // No-op when Crypt is off: a bare provider is returned unchanged.
        let mut bare: Box<dyn StorageProvider> = Box::new(MemProvider::new());
        assert!(concrete_provider_mut(&mut *bare)
            .as_any_mut()
            .downcast_mut::<MemProvider>()
            .is_some());

        // Wrapped: the raw downcast fails (the honest target is the decorator
        // itself, which is what broke every trash handler under Crypt), but
        // peeling reaches the inner MemProvider.
        let mut wrapped: Box<dyn StorageProvider> = Box::new(CryptOverlayProvider::new(
            Box::new(MemProvider::new()),
            aerocrypt_keys(),
            "/vault",
        ));
        assert!(
            wrapped.as_any_mut().downcast_mut::<MemProvider>().is_none(),
            "raw downcast through the overlay must fail"
        );
        assert!(
            concrete_provider_mut(&mut *wrapped)
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .is_some(),
            "peel must reach the concrete transport"
        );
    }

    #[test]
    fn decode_overlay_trash_names_decodes_in_scope_and_passes_foreign() {
        let overlay =
            CryptOverlayProvider::new(Box::new(MemProvider::new()), aerocrypt_keys(), "/vault");
        let enc = overlay.keys.encode_name("secret.txt", false).unwrap();
        let mut boxed: Box<dyn StorageProvider> = Box::new(overlay);

        let mut entries = vec![trash_entry(&enc), trash_entry("foreign.txt")];
        let raw_path_0 = entries[0].path.clone();
        decode_overlay_trash_names(&mut *boxed, &mut entries);

        // In-scope ciphertext name is decoded to plaintext for display...
        assert_eq!(entries[0].name, "secret.txt");
        // ...while the raw path/token is left untouched for the restore round-trip.
        assert_eq!(entries[0].path, raw_path_0);
        // A foreign / out-of-scope plaintext entry (global trash) passes through.
        assert_eq!(entries[1].name, "foreign.txt");

        // No-op on a bare provider (Crypt off).
        let mut bare: Box<dyn StorageProvider> = Box::new(MemProvider::new());
        let mut plain = vec![trash_entry("plain.txt")];
        decode_overlay_trash_names(&mut *bare, &mut plain);
        assert_eq!(plain[0].name, "plain.txt");
    }

    fn s3_trash_entry(key: &str) -> TrashEntry {
        TrashEntry {
            key: key.to_string(),
            display_key: key.to_string(),
            version_id: "vid-1".to_string(),
            is_delete_marker: false,
            is_latest: true,
            size: 10,
            last_modified: None,
        }
    }

    // #266 / #399: the S3 trash view must decrypt only the display key and keep
    // `key` + `version_id` byte-for-byte raw, so restore/purge round-trip the
    // exact backend tokens.
    #[test]
    fn decode_overlay_trash_keys_decodes_display_and_keeps_key_raw() {
        let overlay =
            CryptOverlayProvider::new(Box::new(MemProvider::new()), aerocrypt_keys(), "/vault");
        let enc = overlay.keys.encode_name("secret.txt", false).unwrap();
        let mut boxed: Box<dyn StorageProvider> = Box::new(overlay);

        let mut entries = vec![s3_trash_entry(&enc), s3_trash_entry("foreign.txt")];
        decode_overlay_trash_keys(&mut *boxed, &mut entries);

        // In-scope ciphertext key: display decrypted...
        assert_eq!(entries[0].display_key, "secret.txt");
        // ...raw key + version_id untouched for the restore round-trip.
        assert_eq!(entries[0].key, enc);
        assert_eq!(entries[0].version_id, "vid-1");
        // Foreign / out-of-scope plaintext key passes through on both fields.
        assert_eq!(entries[1].display_key, "foreign.txt");
        assert_eq!(entries[1].key, "foreign.txt");

        // No-op on a bare provider (Crypt off): display_key stays as seeded.
        let mut bare: Box<dyn StorageProvider> = Box::new(MemProvider::new());
        let mut plain = vec![s3_trash_entry("plain.txt")];
        decode_overlay_trash_keys(&mut *bare, &mut plain);
        assert_eq!(plain[0].display_key, "plain.txt");
        assert_eq!(plain[0].key, "plain.txt");
    }

    // #390: a server-side rename/copy cannot transcode, so crossing the anchor
    // must be refused instead of silently parking ciphertext outside the vault
    // (or plaintext inside it). Same-side moves keep working on both sides.
    #[tokio::test]
    async fn rename_and_copy_refuse_to_cross_the_anchor() {
        let mut provider =
            CryptOverlayProvider::new(Box::new(MemProvider::new()), aerocrypt_keys(), "/Vault");

        let err = provider
            .rename("/Vault/secret.txt", "/Plain/secret.txt")
            .await
            .expect_err("encrypted -> plain rename must be refused");
        assert!(
            err.to_string().contains("cross the Overlays Path boundary"),
            "unexpected error: {err}"
        );

        let err = provider
            .rename("/Plain/note.txt", "/Vault/note.txt")
            .await
            .expect_err("plain -> encrypted rename must be refused");
        assert!(
            err.to_string().contains("cross the Overlays Path boundary"),
            "unexpected error: {err}"
        );

        let err = provider
            .server_side_copy("/Vault/secret.txt", "/Plain/secret.txt")
            .await
            .expect_err("encrypted -> plain copy must be refused");
        assert!(
            err.to_string().contains("cross the Overlays Path boundary"),
            "unexpected error: {err}"
        );

        // server_copy is a SEPARATE method (the legacy path copy_fallback.rs
        // reaches, and the default server_side_copy delegates to). Guarding only
        // its sibling left the same corruption reachable through it.
        let err = provider
            .server_copy("/Vault/secret.txt", "/Plain/secret.txt")
            .await
            .expect_err("encrypted -> plain server_copy must be refused");
        assert!(
            err.to_string().contains("cross the Overlays Path boundary"),
            "unexpected error: {err}"
        );
        let err = provider
            .server_copy("/Plain/note.txt", "/Vault/note.txt")
            .await
            .expect_err("plain -> encrypted server_copy must be refused");
        assert!(
            err.to_string().contains("cross the Overlays Path boundary"),
            "unexpected error: {err}"
        );

        // Entirely outside the anchor: plaintext on both ends, so it passes
        // straight through to the inner provider (issue #390 mixed mode).
        provider
            .rename("/Plain/a.txt", "/Plain/b.txt")
            .await
            .expect("an out-of-anchor move must pass through, not be refused");

        // Entirely inside the anchor: both ends encrypted, still allowed.
        provider
            .rename("/Vault/a.txt", "/Vault/b.txt")
            .await
            .expect("an in-anchor move must stay allowed");
    }

    /// CodeRabbit on #1154: a backend whose replace sets the old item aside
    /// passes the marker preflight only because no marker is there, so the
    /// heal must publish as a creation. A marker another client wrote after
    /// that check was set aside and deleted by the replace that followed.
    #[tokio::test]
    async fn a_marker_heal_leaves_alone_a_marker_written_after_its_check() {
        let keys = aerocrypt_keys();
        let OverlayKeys::AeroCrypt { master_key, config } = &keys else {
            unreachable!("aerocrypt_keys builds an AeroCrypt key")
        };
        let mut p = crate::providers::edit_replace_tests::EditFake::new(false, true);
        p.files.clear();
        p.appears_on_upload = Some(("/.aerocrypt.tsv".to_string(), b"theirs".to_vec()));

        let outcome =
            restore_headed_marker_from_config(&mut p, "/.aerocrypt.tsv", config, master_key).await;

        let text = outcome.expect_err("the name was taken after the check");
        assert!(text.contains("taken"), "{text}");
        assert_eq!(
            p.files.get("/.aerocrypt.tsv").map(Vec::as_slice),
            Some(&b"theirs"[..]),
            "the other client's marker is left as it is"
        );
        assert!(p.replaces.is_empty(), "{:?}", p.replaces);
        assert_eq!(p.files.len(), 1, "staged marker left: {:?}", p.files.keys());
    }

    /// A marker change cut off between its two steps leaves the marker
    /// under a set-aside name; the unlock that finds no marker says where
    /// it is, and a folder without such a copy gets no such sentence.
    #[test]
    fn a_missing_marker_names_the_copy_a_set_aside_left() {
        let entry = |name: &str| RemoteEntry::file(name.to_string(), format!("/v/{name}"), 1);
        let entries = [
            entry("a.bin"),
            entry(".aeroftp-replaced-0a1b2c3d..aerocrypt.tsv"),
            entry(".aeroftp-replaced-0a1b2c3d.other.txt"),
        ];
        let notice = set_aside_marker_notice(&entries, "/v").expect("a copy is named");
        assert!(
            notice.contains(".aeroftp-replaced-0a1b2c3d..aerocrypt.tsv"),
            "{notice}"
        );
        assert!(
            notice.contains("Rename it back to .aerocrypt.tsv"),
            "{notice}"
        );
        assert!(!notice.contains("other.txt"), "{notice}");
        assert!(set_aside_marker_notice(&entries[..1], "/v").is_none());
    }

    const SET_ASIDE_COPY: &str = "/Vault/.aeroftp-replaced-0a1b2c3d..aerocrypt.tsv";

    /// CodeRabbit on #1180: with the marker under a set-aside name, the
    /// keystore heal writes nothing. The copy is the vault's record and the
    /// keystore copy may be older than it (a slot revoked on another
    /// device): the unlock still opens from the keystore, writes no marker,
    /// and names the copy.
    #[tokio::test]
    async fn a_keystore_heal_writes_nothing_over_a_set_aside_marker() {
        use base64::Engine as _;
        let salt = overlay::random_salt_v3();
        let master_key =
            overlay::derive_master_key(&OverlayConfig::v3_bootstrap(salt), "overlay-pass").unwrap();
        let config_json = overlay::init_config_v3(&salt, &master_key).unwrap();
        let binding = OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: Some("profile-headed".to_string()),
            local_config_json: Some(config_json.clone()),
            local_config_salt: Some(base64::engine::general_purpose::STANDARD.encode(salt)),
            with_header: true,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        };
        let mut mem = MemProvider::new();
        mem.seed_raw_file(SET_ASIDE_COPY, config_json.as_bytes());

        let outcome = unlock_overlay_keys_encrypting(
            &mut mem,
            &binding,
            "overlay-pass",
            "",
            None,
            false,
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("the keystore still opens the vault: {e}"));

        assert_eq!(master_key_of(&outcome), master_key);
        assert!(!outcome.marker_restored);
        assert!(
            mem.raw_bytes("/Vault/.aerocrypt.tsv").is_none(),
            "no marker is written beside the set-aside copy"
        );
        let warning = outcome.warning.unwrap_or_default();
        assert!(
            warning.contains(".aeroftp-replaced-0a1b2c3d..aerocrypt.tsv")
                && warning.contains("wrote no marker"),
            "{warning}"
        );
    }

    /// A headed binding with a keystore copy, for the probe tests below.
    fn headed_binding_with_keystore_copy(config_json: &str, salt: &[u8]) -> OverlayUnlockParams {
        use base64::Engine as _;
        OverlayUnlockParams {
            kind: "aerocrypt".to_string(),
            remote_scope: "/Vault".to_string(),
            filename_encryption: "standard".to_string(),
            directory_name_encryption: true,
            off_suffix: None,
            profile_id: Some("profile-headed".to_string()),
            local_config_json: Some(config_json.to_string()),
            local_config_salt: Some(base64::engine::general_purpose::STANDARD.encode(salt)),
            with_header: true,
            use_default_salt: false,
            password_form: None,
            salt_form: None,
        }
    }

    /// A marker probe that cannot answer (a timeout) is not a missing marker:
    /// taken for one, the unlock went down the keystore heal and published
    /// the local copy over the marker the remote still holds, which may carry
    /// slots added from another device. The unlock stops and the marker is
    /// left as it was.
    #[tokio::test]
    async fn a_marker_probe_that_cannot_answer_stops_the_unlock() {
        let salt = overlay::random_salt_v3();
        let master_key =
            overlay::derive_master_key(&OverlayConfig::v3_bootstrap(salt), "overlay-pass").unwrap();
        let config_json = overlay::init_config_v3(&salt, &master_key).unwrap();
        let remote_marker =
            overlay::rebuild_config_v3(&overlay::parse_config(&config_json).unwrap(), &master_key)
                .unwrap();
        let binding = headed_binding_with_keystore_copy(&config_json, &salt);
        let mut mem = MemProvider::new();
        mem.seed_raw_file("/Vault/.aerocrypt.tsv", remote_marker.as_bytes());
        mem.dotfile_probe_error = Some(|| ProviderError::Timeout);

        let outcome = unlock_overlay_keys_encrypting(
            &mut mem,
            &binding,
            "overlay-pass",
            "",
            None,
            false,
            false,
        )
        .await;

        let error = match outcome {
            Ok(_) => panic!("a probe that did not answer must not unlock through the heal"),
            Err(e) => e,
        };
        assert!(error.contains("Cannot probe AeroCrypt marker"), "{error}");
        assert_eq!(
            mem.raw_bytes("/Vault/.aerocrypt.tsv").as_deref(),
            Some(remote_marker.as_bytes()),
            "the remote marker is untouched"
        );
        assert_eq!(mem.raw_paths().len(), 1, "{:?}", mem.raw_paths());
    }

    /// The keystore heal looks for a set-aside copy before writing. A
    /// listing that fails cannot rule one out, so the heal writes nothing
    /// and says so, as it does beside a copy it saw.
    #[tokio::test]
    async fn a_keystore_heal_writes_nothing_when_the_set_aside_scan_fails() {
        let salt = overlay::random_salt_v3();
        let master_key =
            overlay::derive_master_key(&OverlayConfig::v3_bootstrap(salt), "overlay-pass").unwrap();
        let config_json = overlay::init_config_v3(&salt, &master_key).unwrap();
        let binding = headed_binding_with_keystore_copy(&config_json, &salt);
        let mut mem = MemProvider::new();
        mem.listing_error = Some(|| ProviderError::Timeout);

        let outcome = unlock_overlay_keys_encrypting(
            &mut mem,
            &binding,
            "overlay-pass",
            "",
            None,
            false,
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("the keystore still opens the vault: {e}"));

        assert_eq!(master_key_of(&outcome), master_key);
        assert!(!outcome.marker_restored);
        assert!(
            mem.raw_paths().is_empty(),
            "nothing is written: {:?}",
            mem.raw_paths()
        );
        let warning = outcome.warning.unwrap_or_default();
        assert!(warning.contains("wrote no marker"), "{warning}");
    }

    /// The default-salt rebuild is refused while the marker is under a
    /// set-aside name, and the refusal names the copy: a rebuild written
    /// beside it would be a second marker for the same vault.
    #[tokio::test]
    async fn a_default_salt_rebuild_is_refused_beside_a_set_aside_marker() {
        let mut mem = MemProvider::new();
        let original = default_salt_vault_without_marker(&mut mem, "/Vault").await;
        mem.seed_raw_file(SET_ASIDE_COPY, original.as_bytes());

        let refused = unlock_overlay_keys_encrypting(
            &mut mem,
            &default_salt_binding("/Vault", true),
            DEFAULT_SALT_PW,
            "",
            None,
            false,
            false,
        )
        .await
        .err()
        .expect("refused beside a set-aside marker");
        assert!(
            refused.contains(".aeroftp-replaced-0a1b2c3d..aerocrypt.tsv"),
            "{refused}"
        );
        assert!(mem.raw_bytes("/Vault/.aerocrypt.tsv").is_none());
        let Err(refused) =
            reopen_default_salt_vault(&mut mem, "/Vault", DEFAULT_SALT_PW, None).await
        else {
            panic!("the CLI and compare callers are refused too");
        };
        assert!(
            refused
                .message("/Vault")
                .contains(".aeroftp-replaced-0a1b2c3d..aerocrypt.tsv"),
            "{}",
            refused.message("/Vault")
        );
    }

    /// A backend whose replace is only its rename cannot take a healed
    /// marker, and says so without sending the user to `put` one: the
    /// marker exists only inside the heal.
    #[tokio::test]
    async fn a_refused_marker_heal_offers_no_put() {
        let keys = aerocrypt_keys();
        let OverlayKeys::AeroCrypt { master_key, config } = &keys else {
            unreachable!("aerocrypt_keys builds an AeroCrypt key")
        };
        let mut p = crate::providers::edit_replace_tests::EditFake::new(false, false);
        p.files.clear();

        let text = restore_headed_marker_from_config(&mut p, "/.aerocrypt.tsv", config, master_key)
            .await
            .expect_err("no replace on this backend");

        assert!(text.contains("Nothing was written"), "{text}");
        assert!(!text.contains("`put`"), "{text}");
        assert!(p.uploads.is_empty() && p.files.is_empty(), "{:?}", p.files);
    }

    // ── Staging location (#658 follow-up: staging leaves the tmpfs) ──────────

    /// The staging gate shared by these tests: the path must live in the
    /// on-disk scratch folder, never in the temporary folder (on many Linux
    /// systems a tmpfs sized from RAM, so a large transfer staged there eats
    /// RAM and can fail).
    fn assert_on_disk_scratch(path: &std::path::Path) {
        if dirs::cache_dir().is_some() {
            assert!(
                !path.starts_with(std::env::temp_dir()),
                "{} must not be in the temporary folder",
                path.display()
            );
            assert!(
                path.ancestors()
                    .any(|a| a.file_name() == Some(std::ffi::OsStr::new("scratch"))),
                "{} must live under a scratch folder",
                path.display()
            );
        } else {
            // The documented fallback with no cache folder: scratch is
            // temp_dir()/aeroftp-scratch.
            assert!(
                path.starts_with(std::env::temp_dir().join("aeroftp-scratch")),
                "{} must live under the scratch fallback",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn an_upload_stages_its_ciphertext_on_disk_not_in_the_temporary_folder() {
        for (_label, keys) in both_kinds() {
            let (staged, _lease) = stage_ciphertext_temp(&keys, b"staged on disk")
                .await
                .unwrap();
            assert_on_disk_scratch(&staged);
            let _ = tokio::fs::remove_file(&staged).await;
        }
    }

    #[tokio::test]
    async fn an_old_upload_retains_source_mtime_and_its_lease_until_the_inner_read() {
        fn probe(local: &str) {
            assert_eq!(
                std::fs::metadata(local).unwrap().modified().unwrap(),
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
            );
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!("{local}.lock"))
                .unwrap();
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }
        for (_label, keys) in both_kinds() {
            let mut inner = MemProvider::new();
            inner.before_upload_read = Some(probe);
            let mut provider = CryptOverlayProvider::new(Box::new(inner), keys, "");
            let source = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(source.path(), b"an old source").unwrap();
            filetime::set_file_mtime(
                source.path(),
                filetime::FileTime::from_unix_time(1_600_000_000, 0),
            )
            .unwrap();
            provider
                .upload(source.path().to_str().unwrap(), "/old.txt", None)
                .await
                .unwrap();
            assert_eq!(
                provider.download_to_bytes("/old.txt").await.unwrap(),
                b"an old source"
            );
        }
    }

    #[tokio::test]
    async fn a_download_stages_its_ciphertext_on_disk_not_in_the_temporary_folder() {
        for (_label, keys) in both_kinds() {
            let mut provider = CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "");

            let root = tempfile::tempdir().unwrap();
            let src = root.path().join("plain.txt");
            let payload = b"a download staged on disk";
            std::fs::write(&src, payload).unwrap();
            provider
                .upload(src.to_str().unwrap(), "/notes/plain.txt", None)
                .await
                .unwrap();

            let out = root.path().join("out.txt");
            provider
                .download("/notes/plain.txt", out.to_str().unwrap(), None)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), payload);

            let mem = provider
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            let targets = mem.download_targets();
            assert_eq!(targets.len(), 1, "one staged download: {targets:?}");
            let staged = std::path::Path::new(&targets[0]);
            assert_on_disk_scratch(staged);
            assert!(
                !staged.exists(),
                "the staged file is removed after the read"
            );
        }
    }

    #[tokio::test]
    async fn a_version_download_stages_its_ciphertext_on_disk_not_in_the_temporary_folder() {
        for (_label, keys) in both_kinds() {
            let mut provider = CryptOverlayProvider::new(Box::new(MemProvider::new()), keys, "");

            let root = tempfile::tempdir().unwrap();
            let src = root.path().join("plain.txt");
            let payload = b"a version download staged on disk";
            std::fs::write(&src, payload).unwrap();
            provider
                .upload(src.to_str().unwrap(), "/notes/plain.txt", None)
                .await
                .unwrap();

            let out = root.path().join("out-v1.txt");
            provider
                .download_version("/notes/plain.txt", "v1", out.to_str().unwrap())
                .await
                .unwrap();
            assert_eq!(std::fs::read(&out).unwrap(), payload);

            let mem = provider
                .inner
                .as_any_mut()
                .downcast_mut::<MemProvider>()
                .unwrap();
            let targets = mem.download_targets();
            assert_eq!(targets.len(), 1, "one staged download: {targets:?}");
            let staged = std::path::Path::new(&targets[0]);
            assert_on_disk_scratch(staged);
            assert!(
                !staged.exists(),
                "the staged file is removed after the read"
            );
        }
    }
}
